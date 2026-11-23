# ironforge

Framework web en Rust inspirado en Laravel. Monorepo (workspace de Cargo, edición 2024):

- `core/` → crate `ironforge`: servidor (hyper + tokio + rustls), router/dispatch, ODM de MongoDB, migraciones, validadores, auth/sesiones, storage, middleware, cache, i18n, log, config.
- `macros/` → crate `ironforge-macros`: macros procedurales (syn 2, quote, darling).

Proyectos relacionados (otros repos): `ironforge_new` (starter kit) y `blacksmith` (CLI).

El detalle de cada módulo está en `.claude/rules/<modulo>.md` y se carga solo al tocar esos archivos.

## Convenciones globales

- **Base de datos: solo MongoDB por ahora.** PostgreSQL vendrá después como feature. IDs y referencias son `mongodb::bson::oid::ObjectId`.
- Comentarios y mensajes en español.
- Configuración global en `core/src/config/config.rs`: `Env` cargado desde `env.json` en un `OnceLock`, accesible con `env()`. Todos los structs de config tienen `Default` y `#[serde(default)]`. Los campos de tiempo llevan la unidad en el nombre (`_seconds`, `_minutes`, `_hours`, `_days`) y exponen un helper que devuelve `Duration`. Config propia de la app va en `env().extensions`.
- Arranque (`config::init`): `load_env` → `log::init` → `ODMongo::init` → `Session::init` → `headers::init`. Un módulo nuevo que necesite Mongo se inicializa después de `ODMongo::init`.
- Singletons globales con `OnceLock` + función de acceso (`env()`, `odm()`, `session()`).
- Errores con `ForgeError` (`core/src/error/`): constructor por status (`ForgeError::internal()`, `not_found()`, ...) encadenado con `.message(..)`, `.caused_by(e)`, `.with_data(..)`.
- Log con `crate::log::{error, warning, info, ...}(msg, Some(json!({ "mod": "modulo::funcion", "error": ... })))` antes de devolver un error interno.
- Estado en memoria con `std::sync::RwLock`/`Mutex` (shardeado si es caliente). **Nunca hacer `.await` con un lock tomado.**
- Diseño de un solo proceso (sin cluster): `core/src/cluster/` está comentado y fuera del build.
- Re-exportar lo público principal desde `core/src/lib.rs`.
- Formato con `rustfmt.toml` del repo.

## Tests

- Tests de API pública en `core/src/test/<modulo>_<archivo>.rs`, registrados en `core/src/test/mod.rs`.
- Tests de funciones privadas en el mismo archivo (`#[cfg(test)] mod tests`).
- Si el test crea `ForgeError`, llamar antes `crate::config::init_test_env()`.

## Comandos

- `cargo check` / `cargo build` / `cargo test` desde la raíz del workspace.
