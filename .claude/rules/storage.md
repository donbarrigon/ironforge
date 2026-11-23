---
paths:
  - "core/src/storage/**"
---
# Storage (`core/src/storage/`)

- `LocalStorage` guarda en `public/storage` (`ROOT`). Todas las rutas que recibe y devuelve son relativas a esa carpeta.
  - Nombre aleatorio de 128 bits (32 hex). Los primeros `2 * lv` caracteres se usan como subcarpetas. `Lv::L0..L4`, por defecto `L2`.
  - API: `save`, `replace`, `save_upload`, `replace_upload` (los uploads hacen `rename` desde `.tmp`, mismo disco), `delete`, `get`, `exists`, `path` (valida la ruta y evita traversal).
  - Solo administra el guardado. Validar el archivo y decidir quién accede es tarea del controller o service.
- `file_server.rs` (privado): `serve_from(c, dir, cache_control)` sirve archivos estáticos.
- `resource_controller::serve` → `public/resources` (`Cache-Control: no-cache`), para `r.get("/resources/*", ..)`.
- `storage_controller::serve` → archivos de `public/storage`.
