---
paths:
  - "core/src/server/**"
  - "core/src/handler/**"
  - "core/src/middleware/**"
---
# Servidor, router, Context y middleware

## Server (`core/src/server/`)
- `Server::start(router)`: instala aws-lc-rs, llama `config::init()` y escucha en `env().server`. HTTPS y autocert (rcgen) son configurables.
- `dispatch.rs` resuelve la ruta y ejecuta middlewares + controller sobre un `Context`.
- `router.rs`: `Controller = Arc<dyn Fn(&mut Context) -> BoxFuture<Result<(), ForgeError>>>`. `Middleware` es el mismo tipo. Árbol de `Segment` con params `{id}` y wildcard `*`.
- `router_builder.rs`: `RouterBuilder` con `get/post/put/delete/patch/...`, `prefix`, `middleware(s)`, `group(s)`, `set_not_found`, `build`. Acepta cualquier `IntoController` (fn async).
- Macro `router_build!` (en `macros/`) para declarar rutas.

## Context (`core/src/handler/`)
- `Context` envuelve el request y arma la respuesta: `get_body::<T>()` (deserializa según Content-Type y corre `Validator`), `raw_body`, `multipart(UploadLimits)`, `response*` (`ok`, `created`, `no_content`, `error`), `stream`, params (`require_param`, `get_param`, `get_param_or`), headers, `ext/set_ext/require_ext`, `ip()`.
- La respuesta se serializa según `accept()` (JSON / MessagePack / ...).
- Un body normal está limitado por `env().server.max_body_bytes`. Un multipart usa `UploadLimits` (builder: `file`, `require`, `files`, `requires`, `only`, `exclude`, `any`, `max_total`). Los archivos subidos (`UploadedFile`) van a `public/storage/.tmp`.
- Los métodos de auth sobre `Context` (`auth`, `try_auth`, `login`, `logout`, `regenerate`) viven en `core/src/auth/context.rs`.

## Middleware (`core/src/middleware/`)
- `rate_limit(max, per_seconds)` por IP + ruta, `rate_limit_ip` solo por IP, y `rate_limit_group(.., "nombre")` con cuenta compartida por nombre.
- Ventana fija, en memoria, shardeado con `Mutex`. IPv6 se cuenta por /64. Se purga al pasar por el shard, sin tareas de fondo.
