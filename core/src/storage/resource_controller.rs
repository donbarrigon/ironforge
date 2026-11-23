//! Archivos estáticos de la web: `public/resources/` (css, js, fuentes, imágenes),
//! relativo a donde se ejecuta el servidor.
//!
//! ```ignore
//! use ironforge::storage::resource_controller;
//! r.get("/resources/*", resource_controller::serve);
//! // /resources/css/auth/login.css → public/resources/css/auth/login.css
//! ```

use super::file_server::serve_from;
use crate::{Context, ForgeError};

/// Carpeta servida, relativa al directorio de trabajo del servidor.
pub const RESOURCES_DIR: &str = "public/resources";

/// Controller para `GET /resources/*`. `Cache-Control: no-cache`: el
/// navegador revalida en cada carga (los nombres no cambian entre builds).
pub async fn serve(c: &mut Context) -> Result<(), ForgeError> {
    serve_from(c, RESOURCES_DIR, "no-cache").await
}
