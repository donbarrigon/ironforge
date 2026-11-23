---
paths:
  - "core/src/auth/**"
---
# Auth, sesiones y CSRF (`core/src/auth/`)

- `Authenticatable` (trait del modelo de usuario): obligatorios `auth_id`, `roles`, `permissions`. Trae helpers `has_role`, `has_any_role`, ... en versión bool y en versión `Result` (403).
- `Auth<T>`: usuario autenticado de un request (`user_id()`, checks de rol/permiso).
- `Session` (singleton, `session()?`): RAM shardeada + persistencia en Mongo (`env().session.collection`, por defecto `sessions`).
  - Cookie = base64url(token ‖ HMAC-SHA256(app.key, token)). En Mongo solo se guarda `token_hash` = SHA-256(token).
  - El usuario vive en RAM como `Arc<dyn Any>` y se obtiene con downcast a `T`.
  - `last_activity`/`expires_at` se actualizan con atómicos y se sincronizan a Mongo por lote cada `sync_interval_seconds`.
  - Expulsión LRU al superar `max_in_memory`. Expiración deslizante (`idle_timeout_minutes`), absoluta (`absolute_timeout_hours`) y "recordarme" (`remember_days`).
  - API: `create`, `get`, `regenerate`, `destroy`, `invalidate_user(_except)`, `list_user`, `destroy_by_id`, `refresh_user`, `flush`.
  - `Session::init` crea los índices: `token_hash` único, TTL sobre `expires_at` y `user_id`. Requiere `ODMongo::init` antes.
- CSRF (`csrf.rs`): `csrf(ctx)` / `validate_csrf(ctx, token)` ligados a la sesión. `csrf_with(value)` / `validate_csrf_with` ligados a un valor arbitrario. TTL `csrf_ttl_minutes`.
- `app.key` (32 bytes base64, prefijo `base64:`): `DEFAULT_APP_KEY` solo se permite con `debug: true`.
