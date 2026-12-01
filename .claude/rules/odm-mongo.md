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
- `trash_model.rs` → `Trash` (colección `trash`): soft delete moviendo el documento completo (`data: Document`). `send(model)`, `recovery::<T>(coll, id)` (reinserta con su `_id` original), `destroy(coll, id)`, `take::<T>(coll, id)` (saca sin reinsertar). Índice único `collection,collection_id`.
- `history_model.rs` → `History` + `ActionType` (colección `history`). `record::<A: Authenticatable>(c, ..)` y `record_with_user(user_id, ..)`; nunca fallan hacia afuera, solo loguean.
- `trash_migration.rs` / `history_migration.rs` → `*_migration_up()` / `*_migration_down()` devuelven `Result<Schema, ForgeError>` para que la migración de la app solo las llame.
- `helpers.rs` → funciones sueltas por nombre de colección (sin modelo), re-exportadas en `ironforge::db`: `insert_one/insert_many/update_one/update_many/delete_one/delete_many`. `update_*` envuelve en `$set` si el doc no trae operadores.

## Reglas

- Cada método nuevo de `ODMongo` va con su espejo en `ODModel` (delegando con `odm()?`).
- `create` asigna `ObjectId::new()` antes de `before_create`.
- `update` hace `$set` del documento completo sin `_id`. `update_fields` aplica rutas con punto, corre `before_update` y solo hace `$set` de los campos de primer nivel que cambiaron.
- `matched_count == 0` / `deleted_count == 0` → `ForgeError::not_found()` + `log::warning`.
- Errores del driver → `ForgeError::internal().message(..).caused_by(e)` + `log::error` con `"mod": "odm::<funcion>"`.
- Los índices de la app se crean con migraciones (`core/src/migration/`, ver `migraciones.md`). Los del framework los crea cada módulo en su `init` (ej. `Session::init`).
