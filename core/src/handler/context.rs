use hyper::body::Bytes;
use hyper::http::Extensions;
use hyper::{Request, Response, body::Incoming, header};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::server::router::Params;
use crate::{
    config::env,
    error::ForgeError,
    handler::{
        BoxStream, ResBody,
        headers::{self, ContentType},
        multipart::{self, Multipart, UploadLimits},
    },
    validator::Validator,
};

/// Dirección de la conexión TCP del cliente. El servidor la pone en las
/// extensions de cada request; se lee con `Context::ip()`.
#[derive(Debug, Clone, Copy)]
pub struct ClientAddr(pub std::net::SocketAddr);

pub struct Context {
    pub r: Request<Incoming>,
    pub w: Option<ResBody>,
    pub status: u16,
    pub locale: String,
    pub headers: header::HeaderMap,
    pub params: Params,
    /// Token de sesión de este request, una vez resuelto por `auth()`/`login()`.
    pub session_id: Option<crate::auth::session::Token>,
    pub extensions: Extensions,
    body_cache: Option<Bytes>,
}

impl Context {
    pub fn new(req: Request<Incoming>) -> Self {
        let locale = req
            .headers()
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| env().app.locale.clone());

        Self {
            r: req,
            w: None,
            status: 200,
            locale,
            headers: header::HeaderMap::new(),
            params: Vec::new(),
            extensions: Extensions::new(),
            session_id: None,
            body_cache: None,
        }
    }

    // ─── Extensions genéricas ────────────────────────────────────────

    pub fn ext<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.extensions.get::<T>()
    }

    pub fn set_ext<T: Clone + Send + Sync + 'static>(&mut self, val: T) {
        self.extensions.insert(val);
    }

    pub fn require_ext<T: Send + Sync + 'static>(&self) -> Result<&T, ForgeError> {
        self.ext::<T>()
            .ok_or_else(|| ForgeError::internal().message("missing context extension"))
    }

    /// Content-Type de lo que llegó en el request. Similar que accept()
    pub fn content_type(&self) -> ContentType {
        self.r
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ContentType::from_header_value)
            .unwrap_or(ContentType::MsgPack)
    }

    /// Formato que el cliente espera de vuelta. Similar que content_type()
    pub fn accept(&self) -> ContentType {
        self.r
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .map(ContentType::from_accept_header)
            .unwrap_or(ContentType::MsgPack)
    }

    // === Headers de salida ======================================

    pub fn set_header(&mut self, name: header::HeaderName, value: &str) -> Result<(), ForgeError> {
        headers::set(&mut self.headers, name, value)
    }

    pub fn get_header(&self, name: &header::HeaderName) -> Option<&str> {
        headers::get(&self.headers, name)
    }

    pub fn remove_header(&mut self, name: &header::HeaderName) -> Option<header::HeaderValue> {
        headers::remove(&mut self.headers, name)
    }

    // === Lectura del body ======================================

    /// Lee y bufferea el body crudo. Cachea el resultado -- Incoming es un
    /// stream que solo se puede consumir una vez, así que si algo ya lo
    /// leyó (este mismo método, llamado antes), se devuelve la copia
    /// cacheada en vez de volver a leer del socket.
    pub async fn raw_body(&mut self) -> Result<Bytes, ForgeError> {
        if let Some(cached) = &self.body_cache {
            return Ok(cached.clone()); // Bytes::clone es barato (Arc por dentro)
        }
        let max = env().server.max_body_bytes;
        if self.content_length().is_some_and(|len| len > max as u64) {
            return Err(ForgeError::payload_too_large().message("request body too large"));
        }
        let limited = http_body_util::Limited::new(self.r.body_mut(), max);
        let collected = http_body_util::BodyExt::collect(limited).await.map_err(|e| {
            if e.is::<http_body_util::LengthLimitError>() {
                ForgeError::payload_too_large().message("request body too large")
            } else {
                ForgeError::bad_request().message(format!("failed to read request body: {e}"))
            }
        })?;
        let bytes = collected.to_bytes();
        self.body_cache = Some(bytes.clone());
        Ok(bytes)
    }

    fn decode<T: DeserializeOwned>(&self, bytes: &[u8]) -> Result<T, ForgeError> {
        match self.content_type() {
            ContentType::MsgPack => rmp_serde::from_slice(bytes)
                .map_err(|e| ForgeError::bad_request().message("invalid msgpack body").caused_by(e)),
            ContentType::Json => serde_json::from_slice(bytes)
                .map_err(|e| ForgeError::bad_request().message("invalid json body").caused_by(e)),
            ContentType::Form => serde_urlencoded::from_bytes(bytes)
                .map_err(|e| ForgeError::bad_request().message("invalid form body").caused_by(e)),
            ContentType::Yaml => serde_yaml::from_slice(bytes)
                .map_err(|e| ForgeError::bad_request().message("invalid yaml body").caused_by(e)),
            other => Err(ForgeError::unsupported_media_type().message(format!(
                "cannot decode body as struct from content-type '{}'",
                other.mime()
            ))),
        }
    }

    /// Lee el body, lo decodifica según el Content-Type (json/msgpack/form/yaml)
    /// a T, y corre sus reglas de validación (T::rules(), que a su vez llama
    /// su propio prepare_for_validation()). Funciona también con
    /// `get_body::<Vec<Item>>()` gracias al impl de Validator para Vec<T>.
    pub async fn get_body<T>(&mut self) -> Result<T, ForgeError>
    where
        T: DeserializeOwned + Validator,
    {
        let bytes = self.raw_body().await?;
        let mut data: T = self.decode(&bytes)?;
        match data.validate(self) {
            Ok(()) => return Ok(data),
            Err(mut ve) => match ve.errors(self.locale.clone()) {
                Ok(_) => return Ok(data),
                Err(e) => return Err(e),
            },
        }
    }

    /// Lee un `multipart/form-data`: los campos de texto quedan en memoria y
    /// cada archivo se escribe a un temporal mientras llega. Lo que no cumple
    /// `limits` corta la lectura en ese momento. Ver [`UploadLimits`].
    ///
    /// No usa `max_body_bytes`: el tope es `limits.max_total()`.
    pub async fn multipart(&mut self, limits: UploadLimits) -> Result<Multipart, ForgeError> {
        if self.body_cache.is_some() {
            return Err(ForgeError::internal().message("request body already read"));
        }
        let boundary = self
            .r
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(multipart::boundary)
            .ok_or_else(|| {
                ForgeError::unsupported_media_type().message("expected multipart/form-data with boundary")
            })?;
        if self.content_length().is_some_and(|len| len > limits.total()) {
            return Err(ForgeError::payload_too_large().message("multipart body too large"));
        }

        let tmp_dir = std::path::Path::new(crate::storage::local_storage::TMP_DIR);
        let mut parser = multipart::Parser::new(&boundary, &limits, tmp_dir, self.locale.clone());
        while let Some(frame) = http_body_util::BodyExt::frame(self.r.body_mut()).await {
            let frame = frame.map_err(|e| {
                ForgeError::bad_request()
                    .message("failed to read request body")
                    .caused_by(e)
            })?;
            if let Ok(data) = frame.into_data() {
                parser.feed(&data).await?;
            }
        }
        parser.finish().await
    }

    fn content_length(&self) -> Option<u64> {
        self.r
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
    }

    // ─── Escritura de respuesta ─────────────────────────────────────────────

    pub fn response_into(&mut self, status: u16, body: Bytes) -> Result<(), ForgeError> {
        self.status = status;
        self.w = Some(ResBody::full(body));
        Ok(())
    }

    pub fn response<T: Serialize>(&mut self, status: u16, data: &T) -> Result<(), ForgeError> {
        let (mime, bytes) = match self.accept() {
            ContentType::Json => match serde_json::to_vec(data) {
                Ok(b) => ("application/json", Bytes::from(b)),
                Err(_) => return self.response_fallback(),
            },
            _ => match rmp_serde::to_vec_named(data) {
                Ok(b) => ("application/msgpack", Bytes::from(b)),
                Err(_) => return self.response_fallback(),
            },
        };

        self.headers
            .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
        self.response_into(status, bytes)
    }

    fn response_fallback(&mut self) -> Result<(), ForgeError> {
        let (mime, bytes) = match self.accept() {
            ContentType::Json => ("application/json", headers::fallback_json_bytes().clone()),
            _ => ("application/msgpack", headers::fallback_msgpack_bytes().clone()),
        };
        self.headers
            .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
        self.response_into(500, bytes)
    }

    pub fn response_error(&mut self, e: ForgeError) -> Result<(), ForgeError> {
        let status = e.status.as_u16();
        self.response(status, &e)
    }

    // ─── Atajos 2xx (CRUD) ───────────────────────────────────────────────────

    pub fn response_ok<T: Serialize>(&mut self, data: &T) -> Result<(), ForgeError> {
        self.response(200, data)
    }

    pub fn response_created<T: Serialize>(&mut self, data: &T) -> Result<(), ForgeError> {
        self.response(201, data)
    }

    pub fn response_accepted<T: Serialize>(&mut self, data: &T) -> Result<(), ForgeError> {
        self.response(202, data)
    }

    pub fn response_no_content(&mut self) -> Result<(), ForgeError> {
        self.response_into(204, Bytes::new())
    }

    // ─── Streaming ───────────────────────────────────────────────────────────
    // Nota: a diferencia de response()/response_ok()/etc, acá NO se setea
    // ningún header automáticamente (ni Content-Type). El controlador es
    // responsable de llamar set_header() antes si lo necesita.

    pub fn stream(&mut self, status: u16, stream: BoxStream) -> Result<(), ForgeError> {
        self.status = status;
        self.w = Some(ResBody::stream(stream));
        Ok(())
    }

    pub fn done(&mut self) -> Result<(), ForgeError> {
        Ok(())
    }

    // ─── Finalización ────────────────────────────────────────────────────────

    pub fn into_response(self) -> Response<ResBody> {
        let body = self.w.unwrap_or_else(|| ResBody::full(Bytes::new()));
        let mut builder = Response::builder().status(self.status);
        if let Some(headers) = builder.headers_mut() {
            *headers = self.headers;
        }
        builder
            .body(body)
            .unwrap_or_else(|_| Response::new(ResBody::full(headers::fallback_json_bytes().clone())))
    }

    /// IP de la conexión del cliente. Detrás de un proxy (nginx, balanceador) es
    /// la IP del proxy: en ese caso habría que leer `X-Forwarded-For` de un proxy
    /// de confianza, cosa que todavía no se hace.
    pub fn ip(&self) -> Option<std::net::IpAddr> {
        self.r.extensions().get::<ClientAddr>().map(|a| a.0.ip())
    }

    pub fn require_param(&self, name: &str) -> Result<&str, ForgeError> {
        self.params
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.value.as_str())
            .ok_or_else(|| ForgeError::bad_request().message(format!("missing param `{}`", name)))
    }

    pub fn get_param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|p| p.name == name).map(|p| p.value.as_str())
    }

    pub fn get_param_or<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.get_param(name).unwrap_or(default)
    }

    /// Valor del query string (`?name=valor`), ya decodificado.
    pub fn get_query(&self, name: &str) -> Option<String> {
        let raw = self.r.uri().query()?;
        serde_urlencoded::from_str::<Vec<(String, String)>>(raw)
            .ok()?
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }

    /// Como `get_query`, pero 400 si no viene.
    pub fn require_query(&self, name: &str) -> Result<String, ForgeError> {
        self.get_query(name)
            .ok_or_else(|| ForgeError::bad_request().message(format!("missing query `{name}`")))
    }

    /// Todo el query string deserializado en `T` (400 si no encaja).
    pub fn query<T: DeserializeOwned>(&self) -> Result<T, ForgeError> {
        serde_urlencoded::from_str(self.r.uri().query().unwrap_or(""))
            .map_err(|e| ForgeError::bad_request().message("Invalid query").caused_by(e))
    }

    /// El `?id=` de las rutas estáticas del API como `ObjectId`: 400 si
    /// falta, 404 si no es un id válido.
    pub fn query_id(&self) -> Result<mongodb::bson::oid::ObjectId, ForgeError> {
        let id = self.require_query("id")?;
        mongodb::bson::oid::ObjectId::parse_str(&id).map_err(|_| ForgeError::not_found())
    }
}
