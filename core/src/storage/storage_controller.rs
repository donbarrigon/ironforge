//! Archivos guardados con [`LocalStorage`](super::LocalStorage): `public/storage/`.
//!
//! ```ignore
//! use ironforge::storage::storage_controller;
//! r.get("/storage/*", storage_controller::serve);
//! // /storage/images/avatars/a3/f9/1c2e...e7.webp → public/storage/images/avatars/...
//! ```
//!
//! Todo lo que está ahí queda público: los archivos privados no van en
//! `LocalStorage`, o se sirven con un controller propio que revise permisos.

use super::file_server::serve_from;
use super::local_storage::ROOT;
use crate::{Context, ForgeError};

/// Controller para `GET /storage/*`. Los nombres son aleatorios y nunca se
/// reescriben, así que el navegador los guarda en caché sin revalidar.
pub async fn serve(c: &mut Context) -> Result<(), ForgeError> {
    serve_from(c, ROOT, "public, max-age=31536000, immutable").await
}
