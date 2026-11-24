//! Recepción de `multipart/form-data`: campos de texto + archivos.
//!
//! El body se lee por partes y cada archivo se escribe directo a un temporal
//! en disco, sin pasar entero por RAM. Las reglas de cada archivo (nombre,
//! tamaño, cantidad, si es obligatorio y su tipo) se declaran antes con
//! [`UploadLimits`]; lo que no cumple se corta apenas se detecta.
//!
//! ```ignore
//! let mut form = c.multipart(
//!     UploadLimits::new()
//!         .require("avatar", 2 * MB).only(["jpg", "png", "webp"])
//!         .files("photos", 10, 3 * MB),
//! ).await?;
//! let data: ProfileForm = form.data(c)?;      // campos de texto → T + validate()
//! let avatar = form.require_file("avatar")?;  // UploadedFile, con dueño
//! let path = LocalStorage::new().save_upload("images/avatars", avatar).await?;
//! ```

use std::path::{Path, PathBuf};

use hyper::body::Bytes;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::error::validation_error::Placeholders;
use crate::validator::required::MSG_REQUIRED;
use crate::{Context, ForgeError, ValidationError, Validator};

pub const KB: u64 = 1024;
pub const MB: u64 = 1024 * KB;

pub const MSG_FILE_MAX: &str = "the :field file may not be greater than :max kilobytes";
pub const MSG_FILE_COUNT: &str = "the :field field may not have more than :max files";
pub const MSG_FILE_ONLY: &str = "the :field file must be of type: :values";
pub const MSG_FILE_NOT_ALLOWED: &str = "the :field file type is not allowed";

/// Tamaño máximo de los headers de cada parte.
const MAX_HEADER_BYTES: usize = 8 * 1024;
/// Cantidad máxima de campos de texto.
const MAX_FIELDS: usize = 64;
/// Tamaño máximo de cada campo de texto.
const MAX_FIELD_BYTES: usize = 64 * 1024;
/// Bytes del inicio de cada archivo que se guardan para detectar su tipo.
const HEAD_BYTES: usize = 512;

/// Extensiones que se rechazan por defecto: el navegador las puede ejecutar
/// (html, svg, js…) o el servidor/SO las puede correr (php, exe, sh…).
/// Se permiten con `.only([...])` explícito o con `.any()`.
pub const DANGEROUS: &[&str] = &[
    "html", "xhtml", "shtml", "svg", "svgz", "xml", "xsl", "xslt", "js", "mjs", "cjs", "php", "phtml", "phar", "asp",
    "aspx", "jsp", "cgi", "pl", "py", "rb", "sh", "bash", "exe", "dll", "bat", "cmd", "com", "msi", "scr", "ps1",
    "vbs", "jar", "swf", "wasm", "hta", "htaccess", "elf",
];

// ─── UploadLimits ───────────────────────────────────────────────────────────

/// Reglas de los archivos que acepta un endpoint. Solo se aceptan archivos
/// en los campos declarados; uno en un campo no declarado responde 400.
///
/// `.only()`, `.exclude()` y `.any()` afectan solo al último campo declarado.
#[derive(Debug, Clone, Default)]
pub struct UploadLimits {
    rules: Vec<FileRule>,
    max_total: Option<u64>,
}

#[derive(Debug, Clone)]
struct FileRule {
    name: String,
    max_count: usize,
    max_bytes: u64,
    required: bool,
    only: Vec<String>,
    exclude: Vec<String>,
    any: bool,
}

impl UploadLimits {
    pub fn new() -> Self {
        Self::default()
    }

    /// Un archivo opcional en `name`, de hasta `max_bytes`.
    pub fn file(self, name: &str, max_bytes: u64) -> Self {
        self.rule(name, 1, max_bytes, false)
    }

    /// Un archivo obligatorio en `name`, de hasta `max_bytes`.
    pub fn require(self, name: &str, max_bytes: u64) -> Self {
        self.rule(name, 1, max_bytes, true)
    }

    /// Hasta `max_count` archivos opcionales en `name`, de hasta `max_bytes` cada uno.
    pub fn files(self, name: &str, max_count: usize, max_bytes: u64) -> Self {
        self.rule(name, max_count, max_bytes, false)
    }

    /// Entre 1 y `max_count` archivos en `name`, de hasta `max_bytes` cada uno.
    pub fn requires(self, name: &str, max_count: usize, max_bytes: u64) -> Self {
        self.rule(name, max_count, max_bytes, true)
    }

    /// Solo acepta estas extensiones (`"jpg"`, `".PNG"`…). Gana sobre la lista
    /// de peligrosos: `.only(["svg"])` permite svg.
    pub fn only<S: Into<String>>(mut self, exts: impl IntoIterator<Item = S>) -> Self {
        self.last().only = exts.into_iter().filter_map(|e| canonical_ext(&e.into())).collect();
        self
    }

    /// Rechaza estas extensiones, además de las peligrosas (salvo con `.any()`).
    pub fn exclude<S: Into<String>>(mut self, exts: impl IntoIterator<Item = S>) -> Self {
        self.last().exclude = exts.into_iter().filter_map(|e| canonical_ext(&e.into())).collect();
        self
    }

    /// Acepta cualquier tipo, también los de [`DANGEROUS`]. Si se suben html o
    /// js a `public/storage` es responsabilidad de quien usa `.any()`.
    pub fn any(mut self) -> Self {
        self.last().any = true;
        self
    }

    /// Tope de todo el body. Por defecto: la suma de los límites de cada campo + 1 MB.
    pub fn max_total(mut self, bytes: u64) -> Self {
        self.max_total = Some(bytes);
        self
    }

    fn rule(mut self, name: &str, max_count: usize, max_bytes: u64, required: bool) -> Self {
        self.rules.retain(|r| r.name != name);
        self.rules.push(FileRule {
            name: name.to_string(),
            max_count: max_count.max(1),
            max_bytes,
            required,
            only: Vec::new(),
            exclude: Vec::new(),
            any: false,
        });
        self
    }

    /// Error de programación (no de datos): por eso panic y no Result.
    fn last(&mut self) -> &mut FileRule {
        self.rules
            .last_mut()
            .expect("UploadLimits: call .file()/.require()/.files()/.requires() before .only()/.exclude()/.any()")
    }

    pub(crate) fn total(&self) -> u64 {
        self.max_total.unwrap_or_else(|| {
            self.rules
                .iter()
                .map(|r| r.max_bytes.saturating_mul(r.max_count as u64))
                .fold(MB, u64::saturating_add)
        })
    }
}

impl FileRule {
    /// `None` si la extensión se acepta; si no, el error para el campo.
    fn reject(&self, ext: &str) -> Option<(String, Placeholders)> {
        let ph = |extra: Option<String>| {
            let mut p: Placeholders = vec![("field", self.name.clone())];
            if let Some(v) = extra {
                p.push(("values", v));
            }
            p
        };
        if !self.only.is_empty() {
            if self.only.iter().any(|e| e == ext) {
                return None;
            }
            return Some((MSG_FILE_ONLY.to_string(), ph(Some(self.only.join(", ")))));
        }
        let excluded = self.exclude.iter().any(|e| e == ext);
        let dangerous = !self.any && DANGEROUS.contains(&ext);
        (excluded || dangerous).then(|| (MSG_FILE_NOT_ALLOWED.to_string(), ph(None)))
    }
}

// ─── UploadedFile ───────────────────────────────────────────────────────────

/// Archivo recibido, guardado en un temporal. Si no se guarda con
/// `LocalStorage::save_upload`, el temporal se borra al soltarlo.
#[derive(Debug)]
pub struct UploadedFile {
    field: String,
    filename: Option<String>,
    content_type: Option<String>,
    size: u64,
    ext: String,
    head: Vec<u8>,
    tmp: Option<PathBuf>,
}

impl UploadedFile {
    /// Nombre del campo del form.
    pub fn field(&self) -> &str {
        &self.field
    }

    /// Nombre que mandó el cliente, sin carpetas. Solo informativo: nunca
    /// usarlo para armar rutas.
    pub fn filename(&self) -> Option<&str> {
        self.filename.as_deref()
    }

    /// Content-Type que declaró el cliente. No es confiable; el tipo real es `ext()`.
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Extensión real (detectada por los primeros bytes, o la del nombre si
    /// no se reconoce), en minúsculas y sin punto. Vacía si no se sabe.
    pub fn ext(&self) -> &str {
        &self.ext
    }

    /// Ruta del temporal, para leerlo por partes antes de guardarlo.
    pub fn path(&self) -> Option<&Path> {
        self.tmp.as_deref()
    }

    /// Lee el archivo completo en memoria (ej. para redimensionar una imagen).
    pub async fn read(&self) -> Result<Bytes, ForgeError> {
        let path = self
            .path()
            .ok_or_else(|| ForgeError::internal().message("uploaded file already saved"))?;
        tokio::fs::read(path).await.map(Bytes::from).map_err(|e| {
            ForgeError::internal()
                .message("failed to read uploaded file")
                .caused_by(e)
        })
    }

    /// Entrega el temporal a quien lo va a mover; desde ahí el `Drop` ya no lo borra.
    pub(crate) fn take_tmp(&mut self) -> Option<PathBuf> {
        self.tmp.take()
    }
}

impl Drop for UploadedFile {
    fn drop(&mut self) {
        if let Some(path) = self.tmp.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

// ─── Multipart ──────────────────────────────────────────────────────────────

/// Form ya recibido. Los errores de archivos obligatorios que faltan quedan
/// pendientes: `data()` los devuelve junto con los de `T` en un solo 422, y
/// `take_file`/`take_files`/`require_file` los devuelven si no se llamó `data()`.
pub struct Multipart {
    fields: Vec<(String, String)>,
    files: Vec<UploadedFile>,
    missing: Vec<(String, String, Placeholders)>,
    locale: String,
}

impl Multipart {
    /// Decodifica los campos de texto a `T` y corre su validación. Si además
    /// faltan archivos obligatorios, van en el mismo 422.
    pub fn data<T: DeserializeOwned + Validator>(&mut self, c: &mut Context) -> Result<T, ForgeError> {
        let encoded = serde_urlencoded::to_string(&self.fields).map_err(|e| {
            ForgeError::bad_request()
                .message("invalid multipart fields")
                .caused_by(e)
        })?;
        let mut data: T = serde_urlencoded::from_str(&encoded).map_err(|e| {
            ForgeError::bad_request()
                .message("invalid multipart fields")
                .caused_by(e)
        })?;

        let mut ve = match data.validate(c) {
            Ok(()) => ValidationError::new(),
            Err(ve) => ve,
        };
        for (field, msg, ph) in self.missing.drain(..) {
            ve.push(field, msg, ph);
        }
        ve.errors(c.locale.clone())?;
        Ok(data)
    }

    /// Valor crudo de un campo de texto.
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// Saca el primer archivo de `name`, si vino.
    pub fn take_file(&mut self, name: &str) -> Result<Option<UploadedFile>, ForgeError> {
        self.check_missing()?;
        Ok(self
            .files
            .iter()
            .position(|f| f.field == name)
            .map(|i| self.files.remove(i)))
    }

    /// Saca el primer archivo de `name`; 422 si no vino.
    pub fn require_file(&mut self, name: &str) -> Result<UploadedFile, ForgeError> {
        match self.take_file(name)? {
            Some(f) => Ok(f),
            None => Err(field_error(
                name,
                MSG_REQUIRED.to_string(),
                vec![("field", name.to_string())],
                &self.locale,
            )),
        }
    }

    /// Saca todos los archivos de `name`, en el orden en que llegaron.
    pub fn take_files(&mut self, name: &str) -> Result<Vec<UploadedFile>, ForgeError> {
        self.check_missing()?;
        let (taken, rest) = std::mem::take(&mut self.files)
            .into_iter()
            .partition(|f| f.field == name);
        self.files = rest;
        Ok(taken)
    }

    fn check_missing(&mut self) -> Result<(), ForgeError> {
        if self.missing.is_empty() {
            return Ok(());
        }
        let mut ve = ValidationError::new();
        for (field, msg, ph) in self.missing.drain(..) {
            ve.push(field, msg, ph);
        }
        ve.errors(self.locale.clone())
    }
}

// ─── Parser ─────────────────────────────────────────────────────────────────

/// Parser por empuje: se le pasan los chunks del body con `feed()` según van
/// llegando y al final `finish()`. No depende de hyper, así se prueba con
/// chunks de cualquier tamaño.
pub(crate) struct Parser<'a> {
    limits: &'a UploadLimits,
    tmp_dir: &'a Path,
    locale: String,
    /// `\r\n--boundary`
    delim: Vec<u8>,
    buf: Vec<u8>,
    state: State,
    total: u64,
    max_total: u64,
    fields: Vec<(String, String)>,
    files: Vec<UploadedFile>,
    sink: Sink,
    tmp_dir_ready: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    Preamble,
    AfterDelim,
    Headers,
    Body,
    End,
}

enum Sink {
    None,
    /// Parte de archivo con nombre vacío: el navegador la manda así cuando el
    /// input no tiene archivo. Se descarta.
    Skip,
    Text {
        name: String,
        data: Vec<u8>,
    },
    File {
        file: UploadedFile,
        writer: BufWriter<tokio::fs::File>,
        rule: usize,
        checked: bool,
    },
}

impl<'a> Parser<'a> {
    pub(crate) fn new(boundary: &str, limits: &'a UploadLimits, tmp_dir: &'a Path, locale: String) -> Self {
        let mut delim = b"\r\n--".to_vec();
        delim.extend_from_slice(boundary.as_bytes());
        Self {
            limits,
            tmp_dir,
            locale,
            delim,
            // El primer delimitador no lleva \r\n delante; con esto se busca
            // siempre el mismo patrón.
            buf: b"\r\n".to_vec(),
            state: State::Preamble,
            total: 0,
            max_total: limits.total(),
            fields: Vec::new(),
            files: Vec::new(),
            sink: Sink::None,
            tmp_dir_ready: false,
        }
    }

    pub(crate) async fn feed(&mut self, chunk: &[u8]) -> Result<(), ForgeError> {
        self.total += chunk.len() as u64;
        if self.total > self.max_total {
            return Err(ForgeError::payload_too_large().message("multipart body too large"));
        }
        if self.state == State::End {
            return Ok(()); // epílogo: se ignora
        }
        self.buf.extend_from_slice(chunk);
        self.process().await
    }

    pub(crate) async fn finish(self) -> Result<Multipart, ForgeError> {
        if self.state != State::End {
            return Err(ForgeError::bad_request().message("incomplete multipart body"));
        }
        let mut missing = Vec::new();
        for r in self.limits.rules.iter().filter(|r| r.required) {
            if !self.files.iter().any(|f| f.field == r.name) {
                missing.push((
                    r.name.clone(),
                    MSG_REQUIRED.to_string(),
                    vec![("field", r.name.clone())],
                ));
            }
        }
        Ok(Multipart {
            fields: self.fields,
            files: self.files,
            missing,
            locale: self.locale,
        })
    }

    async fn process(&mut self) -> Result<(), ForgeError> {
        loop {
            match self.state {
                State::Preamble => match find(&self.buf, &self.delim) {
                    Some(i) => {
                        self.buf.drain(..i + self.delim.len());
                        self.state = State::AfterDelim;
                    }
                    None => {
                        let keep = self.delim.len() - 1;
                        if self.buf.len() > keep {
                            self.buf.drain(..self.buf.len() - keep);
                        }
                        return Ok(());
                    }
                },
                State::AfterDelim => {
                    if self.buf.len() < 2 {
                        return Ok(());
                    }
                    if self.buf.starts_with(b"--") {
                        self.buf.clear();
                        self.state = State::End;
                        return Ok(());
                    }
                    if !self.buf.starts_with(b"\r\n") {
                        return Err(malformed("invalid boundary delimiter"));
                    }
                    self.buf.drain(..2);
                    self.state = State::Headers;
                }
                State::Headers => {
                    if self.buf.starts_with(b"\r\n") {
                        return Err(malformed("part without headers"));
                    }
                    let Some(i) = find(&self.buf, b"\r\n\r\n") else {
                        if self.buf.len() > MAX_HEADER_BYTES {
                            return Err(ForgeError::request_header_fields_too_large()
                                .message("multipart part headers too large"));
                        }
                        return Ok(());
                    };
                    if i > MAX_HEADER_BYTES {
                        return Err(
                            ForgeError::request_header_fields_too_large().message("multipart part headers too large")
                        );
                    }
                    let headers = parse_part_headers(&self.buf[..i])?;
                    self.buf.drain(..i + 4);
                    self.open(headers).await?;
                    self.state = State::Body;
                }
                State::Body => match find(&self.buf, &self.delim) {
                    Some(i) => {
                        let data: Vec<u8> = self.buf.drain(..i).collect();
                        self.write(&data).await?;
                        self.buf.drain(..self.delim.len());
                        self.close().await?;
                        self.state = State::AfterDelim;
                    }
                    None => {
                        // Lo último puede ser el comienzo del delimitador partido entre chunks.
                        let keep = self.delim.len() - 1;
                        if self.buf.len() > keep {
                            let data: Vec<u8> = self.buf.drain(..self.buf.len() - keep).collect();
                            self.write(&data).await?;
                        }
                        return Ok(());
                    }
                },
                State::End => return Ok(()),
            }
        }
    }

    async fn open(&mut self, h: PartHeaders) -> Result<(), ForgeError> {
        let Some(filename) = h.filename else {
            if self.fields.len() >= MAX_FIELDS {
                return Err(ForgeError::payload_too_large().message("too many multipart fields"));
            }
            self.sink = Sink::Text {
                name: h.name,
                data: Vec::new(),
            };
            return Ok(());
        };

        if filename.is_empty() {
            self.sink = Sink::Skip;
            return Ok(());
        }

        let Some(rule) = self.limits.rules.iter().position(|r| r.name == h.name) else {
            return Err(ForgeError::bad_request().message(format!("unexpected file field `{}`", h.name)));
        };
        let r = &self.limits.rules[rule];
        if self.files.iter().filter(|f| f.field == h.name).count() >= r.max_count {
            return Err(field_error(
                &r.name,
                MSG_FILE_COUNT.to_string(),
                vec![("field", r.name.clone()), ("max", r.max_count.to_string())],
                &self.locale,
            ));
        }

        if !self.tmp_dir_ready {
            tokio::fs::create_dir_all(self.tmp_dir).await.map_err(tmp_error)?;
            self.tmp_dir_ready = true;
        }
        let path = self
            .tmp_dir
            .join(format!("{}.part", crate::storage::local_storage::random_hex()?));
        // El UploadedFile se crea antes que el archivo: si algo falla desde
        // acá, su Drop borra el temporal.
        let file = UploadedFile {
            field: h.name,
            filename: Some(filename),
            content_type: h.content_type,
            size: 0,
            ext: String::new(),
            head: Vec::new(),
            tmp: Some(path.clone()),
        };
        let handle = tokio::fs::File::create(&path).await.map_err(tmp_error)?;
        self.sink = Sink::File {
            file,
            writer: BufWriter::with_capacity(64 * 1024, handle),
            rule,
            checked: false,
        };
        Ok(())
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), ForgeError> {
        if data.is_empty() {
            return Ok(());
        }
        match &mut self.sink {
            Sink::None | Sink::Skip => Ok(()),
            Sink::Text { data: buf, .. } => {
                if buf.len() + data.len() > MAX_FIELD_BYTES {
                    return Err(ForgeError::payload_too_large().message("multipart field too large"));
                }
                buf.extend_from_slice(data);
                Ok(())
            }
            Sink::File {
                file,
                writer,
                rule,
                checked,
            } => {
                let r = &self.limits.rules[*rule];
                file.size += data.len() as u64;
                if file.size > r.max_bytes {
                    return Err(field_error(
                        &r.name,
                        MSG_FILE_MAX.to_string(),
                        vec![("field", r.name.clone()), ("max", (r.max_bytes / KB).to_string())],
                        &self.locale,
                    ));
                }
                if file.head.len() < HEAD_BYTES {
                    let n = (HEAD_BYTES - file.head.len()).min(data.len());
                    file.head.extend_from_slice(&data[..n]);
                }
                // Se revisa el tipo apenas hay suficientes bytes, sin esperar el archivo entero.
                if !*checked && file.head.len() == HEAD_BYTES {
                    check_kind(file, r, &self.locale)?;
                    *checked = true;
                }
                writer.write_all(data).await.map_err(tmp_error)
            }
        }
    }

    async fn close(&mut self) -> Result<(), ForgeError> {
        match std::mem::replace(&mut self.sink, Sink::None) {
            Sink::None | Sink::Skip => Ok(()),
            Sink::Text { name, data } => {
                let value =
                    String::from_utf8(data).map_err(|_| malformed("multipart text field is not valid UTF-8"))?;
                self.fields.push((name, value));
                Ok(())
            }
            Sink::File {
                mut file,
                mut writer,
                rule,
                checked,
            } => {
                if !checked {
                    check_kind(&mut file, &self.limits.rules[rule], &self.locale)?;
                }
                writer.flush().await.map_err(tmp_error)?;
                drop(writer);
                self.files.push(file);
                Ok(())
            }
        }
    }
}

/// Calcula la extensión real del archivo y la valida contra la regla del campo.
fn check_kind(file: &mut UploadedFile, rule: &FileRule, locale: &str) -> Result<(), ForgeError> {
    let from_name = file
        .filename
        .as_deref()
        .and_then(|n| n.rsplit_once('.'))
        .and_then(|(_, e)| canonical_ext(e))
        .unwrap_or_default();
    file.ext = real_ext(&file.head, &from_name);
    match rule.reject(&file.ext) {
        None => Ok(()),
        Some((msg, ph)) => Err(field_error(&rule.name, msg, ph, locale)),
    }
}

// ─── Detección de tipo ──────────────────────────────────────────────────────

/// Extensión real: la que dicen los primeros bytes si se reconocen; si no, la del nombre.
fn real_ext(head: &[u8], from_name: &str) -> String {
    const ZIP_FAMILY: &[&str] = &["docx", "xlsx", "pptx", "odt", "ods", "odp", "epub", "jar", "apk"];
    match sniff(head) {
        Some("zip") if ZIP_FAMILY.contains(&from_name) => from_name.to_string(),
        Some("webm") if from_name == "mkv" => from_name.to_string(),
        Some(ext) => ext.to_string(),
        None => from_name.to_string(),
    }
}

/// Reconoce el tipo por los primeros bytes (magic numbers).
fn sniff(h: &[u8]) -> Option<&'static str> {
    let at = |i: usize, sig: &[u8]| h.len() >= i + sig.len() && &h[i..i + sig.len()] == sig;

    if at(0, &[0xFF, 0xD8, 0xFF]) {
        return Some("jpg");
    }
    if at(0, b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if at(0, b"GIF87a") || at(0, b"GIF89a") {
        return Some("gif");
    }
    if at(0, b"RIFF") && at(8, b"WEBP") {
        return Some("webp");
    }
    if at(0, b"RIFF") && at(8, b"WAVE") {
        return Some("wav");
    }
    if at(4, b"ftyp") {
        return Some(match h.get(8..12) {
            Some(b"heic" | b"heix" | b"mif1" | b"msf1") => "heic",
            Some(b"avif" | b"avis") => "avif",
            Some(b"qt  ") => "mov",
            _ => "mp4",
        });
    }
    if at(0, b"%PDF-") {
        return Some("pdf");
    }
    if at(0, b"PK\x03\x04") {
        return Some("zip");
    }
    if at(0, &[0x1F, 0x8B]) {
        return Some("gz");
    }
    if at(0, b"ID3") || at(0, &[0xFF, 0xFB]) {
        return Some("mp3");
    }
    if at(0, b"OggS") {
        return Some("ogg");
    }
    if at(0, &[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("webm");
    }
    if at(0, b"MZ") {
        return Some("exe");
    }
    if at(0, b"\x7fELF") {
        return Some("elf");
    }
    sniff_markup(h)
}

/// HTML/SVG/XML disfrazados (ej. un `.png` que en realidad es HTML).
fn sniff_markup(h: &[u8]) -> Option<&'static str> {
    let h = h.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(h);
    let start = h.iter().position(|b| !b.is_ascii_whitespace())?;
    if h[start] != b'<' {
        return None;
    }
    let lower = h[start..].to_ascii_lowercase();
    let has = |s: &[u8]| find(&lower, s).is_some();
    if has(b"<svg") {
        return Some("svg");
    }
    if [
        &b"<!doctype html"[..],
        b"<html",
        b"<head",
        b"<body",
        b"<script",
        b"<iframe",
    ]
    .iter()
    .any(|s| has(s))
    {
        return Some("html");
    }
    if lower.starts_with(b"<?xml") {
        return Some("xml");
    }
    None
}

/// `".JPEG"` → `"jpg"`. Solo letras y números ASCII.
fn canonical_ext(ext: &str) -> Option<String> {
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(
        match ext.as_str() {
            "jpeg" | "jpe" | "jfif" => "jpg",
            "htm" => "html",
            "tif" => "tiff",
            "heif" => "heic",
            other => other,
        }
        .to_string(),
    )
}

// ─── Headers ────────────────────────────────────────────────────────────────

/// Boundary del header `Content-Type: multipart/form-data; boundary=...`.
pub(crate) fn boundary(content_type: &str) -> Option<String> {
    let mut parts = content_type.split(';');
    if !parts.next()?.trim().eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    parts
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, v)| v.trim().trim_matches('"').to_string())
        .filter(|b| (1..=70).contains(&b.len()))
}

struct PartHeaders {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
}

fn parse_part_headers(raw: &[u8]) -> Result<PartHeaders, ForgeError> {
    let raw = std::str::from_utf8(raw).map_err(|_| malformed("multipart headers are not valid UTF-8"))?;
    let mut disposition = None;
    let mut content_type = None;
    for line in raw.split("\r\n") {
        let Some((k, v)) = line.split_once(':') else {
            return Err(malformed("invalid multipart header"));
        };
        let k = k.trim();
        if k.eq_ignore_ascii_case("content-disposition") {
            disposition = Some(v.trim());
        } else if k.eq_ignore_ascii_case("content-type") {
            content_type = Some(v.trim().to_string());
        }
    }

    let disposition = disposition.ok_or_else(|| malformed("multipart part without Content-Disposition"))?;
    let params = parse_params(disposition);
    if !params
        .first()
        .is_some_and(|(k, v)| v.is_none() && k.eq_ignore_ascii_case("form-data"))
    {
        return Err(malformed("multipart part is not form-data"));
    }
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .and_then(|(_, v)| v.clone())
    };
    let name = get("name").ok_or_else(|| malformed("multipart part without name"))?;
    // Algunos clientes mandan la ruta completa (C:\fakepath\foto.jpg): se deja solo el nombre.
    let filename = get("filename").map(|f| f.rsplit(['/', '\\']).next().unwrap_or("").to_string());

    Ok(PartHeaders {
        name,
        filename,
        content_type,
    })
}

/// `form-data; name="a"; filename="b;c.jpg"` → `[("form-data", None), ("name", Some("a")), ...]`.
/// Respeta `;` dentro de comillas y `\"` escapado.
fn parse_params(s: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| *c == ';' || c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            return out;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || c == ';' {
                break;
            }
            key.push(c);
            chars.next();
        }
        let key = key.trim().to_string();
        if chars.peek() != Some(&'=') {
            out.push((key, None));
            continue;
        }
        chars.next(); // '='
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let mut value = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        if let Some(n) = chars.next() {
                            value.push(n);
                        }
                    }
                    '"' => break,
                    c => value.push(c),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ';' {
                    break;
                }
                value.push(c);
                chars.next();
            }
            value = value.trim().to_string();
        }
        out.push((key, Some(value)));
    }
}

// ─── Helpers ────────────────────────────────────────────────────────────────

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    let mut i = 0;
    while i <= last_start {
        match haystack[i..=last_start].iter().position(|&b| b == first) {
            Some(p) => i += p,
            None => return None,
        }
        if haystack[i..].starts_with(needle) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn field_error(field: &str, msg: String, ph: Placeholders, locale: &str) -> ForgeError {
    let mut ve = ValidationError::new();
    ve.push(field.to_string(), msg, ph);
    match ve.errors(locale.to_string()) {
        Err(e) => e,
        Ok(()) => ForgeError::unprocessable_entity(),
    }
}

fn malformed(msg: &str) -> ForgeError {
    ForgeError::bad_request().message(format!("malformed multipart body: {msg}"))
}

fn tmp_error(e: std::io::Error) -> ForgeError {
    crate::log::error(
        "Failed to write uploaded file to temp dir",
        Some(serde_json::json!({ "mod": "multipart", "error": e.to_string() })),
    );
    ForgeError::internal()
        .message("failed to store uploaded file")
        .caused_by(e)
}

// ─── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    const B: &str = "XyZ123boundary";

    fn tmp_dir() -> PathBuf {
        std::env::temp_dir().join(format!(
            "ironforge-mp-{}",
            crate::storage::local_storage::random_hex().unwrap()
        ))
    }

    fn body(parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
        let mut out = b"preambulo ignorado\r\n".to_vec();
        for (name, filename, data) in parts {
            out.extend_from_slice(format!("--{B}\r\n").as_bytes());
            match filename {
                Some(f) => out.extend_from_slice(
                    format!(
                        "Content-Disposition: form-data; name=\"{name}\"; filename=\"{f}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
                    )
                    .as_bytes(),
                ),
                None => out.extend_from_slice(format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes()),
            }
            out.extend_from_slice(data);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(format!("--{B}--\r\nepilogo").as_bytes());
        out
    }

    async fn parse(limits: &UploadLimits, raw: &[u8], chunk: usize) -> Result<Multipart, ForgeError> {
        crate::config::init_test_env();
        let dir = tmp_dir();
        let mut p = Parser::new(B, limits, &dir, "en".into());
        for c in raw.chunks(chunk) {
            p.feed(c).await?;
        }
        p.finish().await
    }

    fn png(size: usize) -> Vec<u8> {
        let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
        // Incluye bytes que se parecen al delimitador para probar el corte.
        v.extend(std::iter::repeat_n(b"\r\n--XyZ".as_slice(), size / 7).flatten());
        v.truncate(size);
        v
    }

    #[tokio::test]
    async fn campos_y_archivo_con_cualquier_tamano_de_chunk() {
        let img = png(3000);
        let raw = body(&[
            ("nombre", None, b"Ana"),
            ("avatar", Some("yo.PNG"), &img),
            ("edad", None, b"30"),
        ]);
        let limits = UploadLimits::new().require("avatar", MB).only(["png"]);
        for chunk in [1, 2, 7, 64, 4096, raw.len()] {
            let mut form = parse(&limits, &raw, chunk).await.unwrap();
            assert_eq!(form.field("nombre"), Some("Ana"));
            assert_eq!(form.field("edad"), Some("30"));
            let f = form.require_file("avatar").unwrap();
            assert_eq!(f.size(), img.len() as u64);
            assert_eq!(f.ext(), "png");
            assert_eq!(f.filename(), Some("yo.PNG"));
            assert_eq!(f.read().await.unwrap().as_ref(), img.as_slice());
            let path = f.path().unwrap().to_path_buf();
            drop(f);
            assert!(!path.exists(), "el Drop borra el temporal");
        }
    }

    #[tokio::test]
    async fn archivo_obligatorio_que_falta() {
        let raw = body(&[("nombre", None, b"Ana")]);
        let limits = UploadLimits::new().require("avatar", MB).file("banner", MB);
        let mut form = parse(&limits, &raw, 16).await.unwrap();
        assert_eq!(form.take_file("banner").unwrap_err().status.as_u16(), 422);

        let mut form = parse(&UploadLimits::new().file("banner", MB), &raw, 16).await.unwrap();
        assert!(form.take_file("banner").unwrap().is_none());
    }

    #[tokio::test]
    async fn input_vacio_del_navegador_se_ignora() {
        let raw = body(&[("avatar", Some(""), b"")]);
        let mut form = parse(&UploadLimits::new().file("avatar", MB), &raw, 16).await.unwrap();
        assert!(form.take_file("avatar").unwrap().is_none());
    }

    #[tokio::test]
    async fn limites() {
        let img = png(2000);
        let raw = body(&[("avatar", Some("a.png"), &img)]);
        // Tamaño por archivo
        let e = parse(&UploadLimits::new().file("avatar", 1000), &raw, 100)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status.as_u16(), 422);
        // Campo no declarado
        let e = parse(&UploadLimits::new().file("otro", MB), &raw, 100)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status.as_u16(), 400);
        // Total
        let e = parse(&UploadLimits::new().file("avatar", MB).max_total(500), &raw, 100)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status.as_u16(), 413);
        // Cantidad
        let raw = body(&[
            ("p", Some("a.png"), &img),
            ("p", Some("b.png"), &img),
            ("p", Some("c.png"), &img),
        ]);
        let e = parse(&UploadLimits::new().files("p", 2, MB), &raw, 100)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status.as_u16(), 422);
        let mut form = parse(&UploadLimits::new().files("p", 3, MB), &raw, 100).await.unwrap();
        assert_eq!(form.take_files("p").unwrap().len(), 3);
    }

    #[tokio::test]
    async fn tipos() {
        let html = b"<!DOCTYPE html><script>alert(1)</script>".to_vec();
        let disfrazado = body(&[("f", Some("foto.png"), &html)]);
        // Por defecto se rechaza html aunque diga .png
        let e = parse(&UploadLimits::new().file("f", MB), &disfrazado, 8)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status.as_u16(), 422);
        // .any() lo permite y lo guarda como html
        let mut form = parse(&UploadLimits::new().file("f", MB).any(), &disfrazado, 8)
            .await
            .unwrap();
        assert_eq!(form.take_file("f").unwrap().unwrap().ext(), "html");

        let txt = body(&[("f", Some("notas.TXT"), b"hola")]);
        let mut form = parse(&UploadLimits::new().file("f", MB), &txt, 8).await.unwrap();
        assert_eq!(form.take_file("f").unwrap().unwrap().ext(), "txt");
        // exclude
        let e = parse(&UploadLimits::new().file("f", MB).exclude(["txt"]), &txt, 8)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status.as_u16(), 422);
        // only
        let e = parse(&UploadLimits::new().file("f", MB).only(["jpeg", "png"]), &txt, 8)
            .await
            .err()
            .unwrap();
        assert_eq!(e.status.as_u16(), 422);
        // .only() afecta solo al último campo
        let l = UploadLimits::new().file("a", MB).only(["png"]).file("f", MB);
        assert!(parse(&l, &txt, 8).await.is_ok());
    }

    #[tokio::test]
    async fn malformados() {
        let limits = UploadLimits::new();
        let incompleto = format!("--{B}\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\nhola");
        assert_eq!(
            parse(&limits, incompleto.as_bytes(), 4)
                .await
                .err()
                .unwrap()
                .status
                .as_u16(),
            400
        );
        let sin_disposition = format!("--{B}\r\nContent-Type: text/plain\r\n\r\nhola\r\n--{B}--");
        assert_eq!(
            parse(&limits, sin_disposition.as_bytes(), 4)
                .await
                .err()
                .unwrap()
                .status
                .as_u16(),
            400
        );
    }

    #[test]
    fn boundary_del_content_type() {
        assert_eq!(boundary("multipart/form-data; boundary=abc").as_deref(), Some("abc"));
        assert_eq!(
            boundary("Multipart/Form-Data; charset=utf-8; BOUNDARY=\"a b\"").as_deref(),
            Some("a b")
        );
        assert_eq!(boundary("application/json; boundary=abc"), None);
        assert_eq!(boundary("multipart/form-data"), None);
    }

    #[test]
    fn params_con_comillas() {
        let p = parse_params(r#"form-data; name="a"; filename="x;\"y\".jpg""#);
        assert_eq!(p[0], ("form-data".into(), None));
        assert_eq!(p[1], ("name".into(), Some("a".into())));
        assert_eq!(p[2], ("filename".into(), Some(r#"x;"y".jpg"#.into())));
    }

    #[test]
    fn sniff_tipos() {
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(sniff(b"\0\0\0\x18ftypheic"), Some("heic"));
        assert_eq!(sniff(b"  \n<svg xmlns=..."), Some("svg"));
        assert_eq!(sniff(b"hola mundo"), None);
        assert_eq!(real_ext(b"PK\x03\x04", "docx"), "docx");
        assert_eq!(real_ext(b"PK\x03\x04", "png"), "zip");
        assert_eq!(canonical_ext(".JPEG").as_deref(), Some("jpg"));
        assert_eq!(canonical_ext("tar.gz"), None);
    }

    #[test]
    fn total_por_defecto() {
        let l = UploadLimits::new().file("a", 2 * MB).files("b", 3, MB);
        assert_eq!(l.total(), 6 * MB);
        assert_eq!(l.max_total(10).total(), 10);
    }
}
