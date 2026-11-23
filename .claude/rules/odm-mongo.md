---
paths:
  - "core/src/db/**"
---
# ODM MongoDB (`core/src/db/`)

- `mongo_odm.rs` → `ODMongo { db_name, client }`. Singleton `ODMONGO` (`OnceLock`), se obtiene con `odm()?`. `ODMongo::init()` lee `env().db` y hace ping con `list_database_names`. `ODMongo::connect(db, uri)` crea una conexión aparte, sin singleton.
- `mongo_model.rs` → trait `ODModel` (Serialize + DeserializeOwned + Clone + Send + Sync + 'static).
  - Obligatorios: `coll_name()`, `get_id()`, `set_id()`.
  - Hooks async con default no-op: `before_/after_` + `create|update|replace|delete`.
  - Métodos de instancia/estáticos que delegan en `odm()?`: `create`, `update`, `update_fields`, `save`, `replace`, `delete`, `*_getting_previous`, `get_by_id`, `get_by_hex_id`, `get_all`, `find`, `exists`, `create_many`, `update_many`.
  - `ODModelCollection` para `Vec<T>`: `create` usa `insert_many` con hooks; el resto va uno a uno (pendiente: bulkWrite).
- `mongo_find.rs` → builder `ODMFind<T, U = T>` (filter, skip, limit, sort, projection). `U` permite proyectar a otro tipo.

## Reglas

- Cada método nuevo de `ODMongo` va con su espejo en `ODModel` (delegando con `odm()?`).
- `create` asigna `ObjectId::new()` antes de `before_create`.
- `update` hace `$set` del documento completo sin `_id`. `update_fields` aplica rutas con punto, corre `before_update` y solo hace `$set` de los campos de primer nivel que cambiaron.
- `matched_count == 0` / `deleted_count == 0` → `ForgeError::not_found()` + `log::warning`.
- Errores del driver → `ForgeError::internal().message(..).caused_by(e)` + `log::error` con `"mod": "odm::<funcion>"`.
- Los índices de la app se crean con migraciones (`core/src/migration/`, ver `migraciones.md`). Los del framework los crea cada módulo en su `init` (ej. `Session::init`).
