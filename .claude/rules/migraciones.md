---
paths:
  - "core/src/migration/**"
  - "core/src/db/**"
---
# Migraciones MongoDB (`core/src/migration/`)

Estilo Laravel, adaptado a Mongo. Implementado; este archivo es la referencia del diseño.

## Archivos

- `migration.rs`: traits `Migration` y `DynMigration` (blanket impl, futures en `Box`).
- `seeder.rs`: traits `Seeder` y `DynSeeder` (mismo patrón).
- `schema.rs`: `Schema` (create/alter/rename/drop/revert/none + config de validación).
- `blueprint.rs`: `Blueprint` (tipos de campo, índices de colección, ops de alter).
- `field.rs`: `FieldDef` (se guarda), `Field<'_, K>` builders tipados por marcador `kind::*`, `Item`.
- `index.rs`: `UniqueType`, `IndexSpec` → `IndexDef` (keys + `IndexOptions` serializado), nombres deterministas.
- `validation.rs`: `Validation`, `ValidationState` (se guarda), generación y fusión del `$jsonSchema`.
- `resolve.rs`: aplica un Blueprint sobre la versión anterior y valida todo, **sin I/O** (testeable).
- `plan.rs`: `Step` (Up/Down), estado desde el historial y validación de planes, **sin I/O** (testeable).
- `runner.rs`: `Migrator` (migrate/run/rollback/reset/refresh/fresh/seed/status/unlock, lock, aplicación en Mongo).
- `cli.rs`: `run()` para el binario `src/bin/migrate` de la app (misma sintaxis que `blacksmith run`).
- `models.rs`: `MigrationRecord`, `SchemaVersion` y `SeedRecord` (implementan `ODModel`).
- Tests: `#[cfg(test)]` en index/validation/resolve/plan/runner/cli, `core/src/test/migration_migration.rs` y `migration_seeder.rs`.

## Trait `Migration`

```rust
pub trait Migration: Send + Sync {
    fn migration_id(&self) -> &'static str;   // lo escribe blacksmith, ej. "261122_1401_create_users"
    fn coll_name(&self) -> &'static str;      // colección que toca la migración
    fn up(&self) -> impl Future<Output = Result<Schema, ForgeError>> + Send;
    fn down(&self) -> impl Future<Output = Result<Schema, ForgeError>> + Send;
    fn after_up(&self) -> impl Future<Output = Result<(), ForgeError>> + Send { async { Ok(()) } }
    fn after_down(&self) -> impl Future<Output = Result<(), ForgeError>> + Send { async { Ok(()) } }
}
```

- Mismo estilo que `ODModel` (`impl Future + Send`). En la app se escribe `async fn up(&self)`.
- El runner usa internamente un trait `DynMigration` (futures en `Box`) con implementación blanket para todo `T: Migration`, para poder guardar `Vec<Box<dyn DynMigration>>`. El usuario no lo ve.
- Orden: el código del driver dentro de `up` corre **antes** de aplicar el `Schema` devuelto, y `after_up` corre **después**. Lo mismo para `down`/`after_down`.
- Un `Err(ForgeError)` detiene la corrida. Solo se registra la migración si terminó bien. No hay DDL transaccional: lo que se alcanzó a hacer queda hecho y el desarrollador hace rollback.

## `migration_id`

- Formato `yymmdd_hhNN_nombre`, por ejemplo `261122_1401_create_users`: fecha `yymmdd`, `_`, hora `hh` + consecutivo `NN` de 2 dígitos dentro de esa hora (01, 02...), todo con ceros a la izquierda.
- Archivo y módulo llevan el prefijo `m` (un módulo de Rust no puede empezar con número): `m261122_1401_create_users.rs` → `mod m261122_1401_create_users;`. El `migration_id` va sin `m`.
- Es un string explícito (no se deriva del nombre del archivo), así renombrar el archivo no la "des-aplica".
- El runner valida que no haya ids duplicados al cargar la lista, y `migrations` tiene un índice único en `migration_id`.
- Ordenadas por `migration_id` como texto.

## Operaciones de `Schema`

| Función | Comportamiento | En `down` |
|---|---|---|
| `Schema::create_collection(\|col\| ..)` | Solo crea. Falla si la colección ya existe (con o sin datos). | `Schema::drop_collection()` explícito |
| `Schema::alter_collection(\|col\| ..)` | Modifica a partir de la última versión en `migration_schemas` (solo se escriben los cambios). Falla si no existe. | `Schema::revert()` (automático) |
| `Schema::rename_collection("old", "new")` | `renameCollection` (conserva índices y validador) y mueve el historial. `coll_name()` debe ser el nombre nuevo. | `rename_collection("new", "old")` explícito |
| `Schema::drop_collection()` | Borra la colección y guarda una versión "dropped". Los datos se pierden. | `create_collection` explícito |
| `Schema::none()` | Migración solo de datos. | — |

- `revert()` solo es válido si la versión que revierte viene de un `alter`. En otro caso es error.
- Para insertar datos en una colección nueva, usar `after_up`. Si se insertan en `up`, Mongo la crea sola y `create_collection` falla.

## Validación

```rust
.validation(Validation::Auto)              // $jsonSchema generado desde el Blueprint
.validation(Validation::Add(doc! {..}))    // Auto + doc fusionado (properties por campo, required unido)
.validation(Validation::Custom(doc! {..})) // solo el doc, ignora el Blueprint
.validation(Validation::Preserve)          // solo en alter: mantiene el modo anterior
.validation_level(ValidationLevel::..)     // enums del driver (mongodb::options)
.validation_action(ValidationAction::..)
.additional_properties(bool)
```

- `create_collection` sin `.validation`: la colección no tiene validador.
- `alter_collection` sin `.validation`: **quita** el validador.
- `Auto`/`Add`/`Custom` en un alter reemplazan lo anterior. El `doc` de un `Add` previo se pierde salvo con `Preserve`.
- `Preserve`: si antes era Auto → Auto regenerado; Add(doc) → regenera el Blueprint y conserva el doc; Custom(doc) → igual; sin validación → sigue sin validación. En `create_collection` es error.

## Tipos de campo (nombres de Laravel en snake_case)

Cada método devuelve un builder propio por tipo (`StringField`, `IntField`, ...). Los modificadores comunes se comparten con un trait, y las combinaciones inválidas no compilan.

| Método | bsonType | Nota |
|---|---|---|
| `id()` | `objectId` | `_id` |
| `string(n)` | `string` | `maxLength` 255 por defecto, `.len(n)` |
| `char(n)` | `string` | longitud fija `.len(n)` → minLength = maxLength |
| `text(n)` | `string` | sin límite |
| `int(n)` | `int`/`long` | `.len(8\|16\|32\|64)`, por defecto 32. 8/16 = `int` con minimum/maximum, 64 = `long`. 128 no está soportado |
| `float(n)` / `double(n)` | `double` | alias |
| `decimal(n)` | `decimal` | `.len(precision, scale)` (jsonSchema no valida p/s, se guarda en el esquema) |
| `boolean(n)` | `bool` | |
| `date(n)` | `date` | fecha a medianoche |
| `date_time(n)` / `timestamp(n)` | `date` | alias. No se usa el `Timestamp` interno de BSON |
| `uuid(n)` | `binData` | subtipo 4 |
| `binary(n)` | `binData` | |
| `json(n)` | `object` | sin esquema interno |
| `object(n, \|b\| ..)` | `object` | con sub-Blueprint |
| `array(n, Item::String)` | `array` | de tipo simple (`Item::String/Int/Long/Double/Decimal/Boolean/Date/ObjectId/Uuid/Json`) |
| `array_of(n, \|b\| ..)` | `array` | de objetos con sub-Blueprint |
| `point(n)` | GeoJSON | |
| `enum_(n, &[..])` | `string` + `enum` | `enum` es palabra reservada |
| `foreign_id(n)` | `objectId` | sin índice automático; `.index()` explícito |
| `morphs(n)` | — | `n_id` + `n_type` + índice compuesto |
| `timestamps()` | — | `created_at` + `updated_at` (`date`) |
| `soft_deletes()` | — | `deleted_at` (date, nullable + optional) + índice. Disponible aunque la app use una colección trash |

- El tipo Rust del modelo debe coincidir con el bsonType (`i32` ↔ int, `i64` ↔ long), porque el validador es estricto.
- No hay `.default()`: Mongo no tiene valores por defecto, eso va en el modelo o en `before_create`.

## Modificadores y validaciones de campo

- Presencia: `.nullable()` (admite `null`) y `.optional()` (admite que el campo no esté). Combinables.
- Mismos nombres en todos los tipos, sin prefijos: `.min()`, `.max()`, `.one_of(&[..])`, `.description()`. Cada tipo los traduce (minLength en strings, minimum en números, minItems en arrays).
- Propias de cada tipo: `pattern()` (strings), `unique_items()` (array), `unsigned()` (números).
- `.len()` y `.min()`/`.max()` conviven: gana el más estricto. Si chocan (ej. `int.len(8).max(500)`), es error antes de ejecutar.
- Los rangos que BSON no tiene nativos se aplican con minimum/maximum.

## Índices

En el campo (crea el campo con su tipo y lo indexa):
- `.index()`, `.unique(UniqueType)`, `.hashed()`
- Ascendente (1) por defecto. `.desc()` lo hace descendente (-1): `col.date_time("created_at").index().desc()`. En el campo **no** se usa `-`.
- `.full_text()`: solo en string/char/text
- `.geo()` (2dsphere): solo en `point`
- `.ttl(seconds)`: solo en date/date_time/timestamp
- Después de cualquiera: `.index_name("..")`, `.index_options(IndexOptions)` (el del driver).

A nivel colección (usa campos que ya existen). String con coma = compuesto, `-` = descendente, punto = anidado:
```rust
col.index("status,-created_at");
col.unique("type_document,document", UniqueType::Normal);
col.full_text("title,body");   // uno por colección
col.hashed("tenant_id");       // un campo, no arrays
col.geo("location");
col.ttl("expires_at", 3600);   // un campo date
col.wildcard("meta.$**");
```
Devuelven un `IndexBuilder` con `.name("..")` y `.options(IndexOptions)`.

Descendente a nivel colección, dos formas equivalentes: `col.index("-created_at")` o `col.index("created_at").desc()`.
- `.desc()` solo en índices de un campo: en un compuesto es error (usar `-` por campo).
- `-` y `.desc()` juntos es error.
- `.desc()` solo existe en `index` y `unique`, no en full_text/hashed/geo/ttl/wildcard.

```rust
pub enum UniqueType { Normal, Sparse, Partial(Document) }
```

- Nombres de índice deterministas estilo Mongo (`email_1`, `type_document_1_document_1`), cambiables con `name`.
- El runner valida antes de ejecutar: un solo full_text, hashed/ttl de un campo, y el tipo del campo contra `migration_schemas` (si no está declarado, avisa). También avisa de `unique Normal` sobre un campo `optional`.

## Solo en `alter_collection`

- Agregar campos o índices con la misma API. Declarar un campo que ya existe es error salvo con `.change()`.
- `col.string("name").max(100).change()`: modifica la definición.
- `col.rename_field("a", "b")`: `$rename` en los documentos + esquema.
- `col.rename_field_schema("a", "b")`: solo el esquema.
- `col.drop_field("x", bool)`: con `true` también hace `$unset` en los datos (un `revert` restaura el esquema, no los datos).
- `col.drop_index("nombre")` / `col.drop_index_on("status,-created_at")`.

## Colecciones del sistema (modelos dentro de ironforge)

- `migrations`: historial append-only `{ migration_id, op: up|down, batch, seq, ran_at }`. El estado de una migración es su último registro (`up` = ejecutada; `down` o sin registro = pendiente). `seq` es el orden global. Ningún comando borra registros salvo `fresh`. Si existe el índice único viejo en `migration_id`, `ensure_system` lo quita.
- `migration_schemas`: una versión por cambio `{ collection, migration_id, batch, version, op: create|alter|rename|drop, fields[], indexes[{name, keys, options}], validation: { mode: none|auto|add|custom, extra, level, action, additional_properties }, created_at }`. El estado actual de una colección es su última versión, y `revert` borra la versión y aplica la anterior.
- `migration_seeds`: un documento por seed `{ seed_id (único), status: ok|error, error, attempts, ran_at }`.
- Nombres configurables en `DbEnv` con default (`migrations`, `migration_schemas`, `migration_seeds`).
- Al correr cualquier comando de migración, si no existen se crean con sus índices.
- Lock de concurrencia: documento `{_id: "lock"}` en `{migrations_collection}_lock`. Si el proceso muere con el lock tomado, se libera con el comando `unlock`.
- `Session::init` sigue creando sus propios índices (no depende de migraciones).

## Seeds

Sin factories ni `down`: solo un id y una función.

```rust
pub struct UsersAdmin;

impl Seeder for UsersAdmin {
    fn seed_id(&self) -> &'static str { "261122_1501_users_admin" }
    fn is_only_dev(&self) -> bool { false }   // opcional, por defecto false
    async fn run(&self) -> Result<(), ForgeError> { .. }
}
```

- `seed_id` con el mismo formato que `migration_id`; archivo con prefijo `s` (`s261122_1501_users_admin.rs`). Corren en orden de id, validados (formato y duplicados) al cargar la lista.
- Termina bien → `status: ok` en `migration_seeds` y no vuelve a correr (salvo `seed [s<id>]`).
- Falla → se registra `status: error` con el mensaje (`attempts` se incrementa siempre), se detiene la corrida y se avisa que puede haber quedado a medias (revisión manual). En la siguiente corrida vuelve a correr; al pasar, el mismo documento queda `ok`.
- `is_only_dev()`: con `app.debug: false` se salta (no se registra, sale `Omitido (solo dev)`). `seed [s<id>]` de un seed solo-dev con debug false es error (se valida toda la lista antes de correr).
- `fresh` borra también `migration_seeds`, así `migration fresh seed` vuelve a sembrar todo.

## Ejecución (binario aparte, nunca la app)

```
mi_app/
├── Cargo.toml              # default-run = "mi_app"
├── src/main.rs             # la app: no conoce las migraciones
└── src/bin/migrate/
    ├── main.rs             # ironforge::migration::run(migrations::migrations(), seeds::seeds()).await
    ├── migrations/
    │   ├── mod.rs          # fn migrations() -> Vec<Box<dyn DynMigration>> (lo mantiene blacksmith)
    │   └── m261122_1401_create_users.rs   # mod m261122_1401_create_users;
    └── seeds/
        ├── mod.rs          # fn seeds() -> Vec<Box<dyn DynSeeder>>
        └── s261122_1501_users_admin.rs
```

- `run` parsea los args y hace un init mínimo: `load_env` + `log` + `ODMongo`, sin Session ni servidor.
- Sintaxis (la misma de `blacksmith run`, que pasa los args tal cual): palabras sin `--` y listas entre corchetes. Los args se unen y se re-tokenizan, así `[a, b]` cortado por la shell se recupera; se admiten espacios y saltos de línea alrededor de las comas.
  - `migration` (pendientes), `migration rollback [step N]`, `migration reset [force]`, `migration refresh [force]`, `migration fresh [force]`, `migration status [json]`, `migration unlock`, `status [json]`, `help`.
  - `migration [m<id>, -m<id>, ...]`: pasos en el orden escrito, `m` = up (exige pendiente), `-m` = down (exige ejecutada), todos en un batch nuevo. No admite flags salvo `seed`.
  - `seed` al final de `migration`, `refresh`, `fresh` o `[...]`: corre los seeds pendientes después; `seed [s<id>, ...]` solo esos.
  - `seed` (nuevos y con error), `seed [s<id>, ...] [force]` (esos, en ese orden, aunque estén ok).
  - Ids con prefijo `m`/`s` obligatorio en la línea de comandos; internamente se guardan sin prefijo.
  - `force`: con `debug: false`, `reset`/`refresh`/`fresh`/`seed [...]` piden confirmación salvo `force`. Todos usan el mismo lock.
  - `status json`: una línea JSON `{ migrations: [{id, collection, applied, last_op, batch, ran_at, in_code}], seeds: [{id, status, error, attempts, only_dev, in_code}] }` para blacksmith.
- Todo comando que ejecuta migraciones arma un plan de `Step` (migrate = ups pendientes en orden de id; rollback = downs del último batch de las ejecutadas, en orden inverso de aplicación; `step N` = las últimas N; reset = todas; refresh = reset + todas las ups en un solo plan y batch) y lo **valida completo antes de ejecutar** (`plan::validate`, simulando el orden). Un `down` se bloquea si una migración aplicada después y todavía ejecutada toca la misma colección (el error dice cuáles bajar primero). La ejecución se detiene en el primer error; lo que ya corrió queda registrado.
- `fresh` borra todas las colecciones de la base (menos `system.*` y el lock), incluidos los registros de migraciones y seeds.
- Desarrollo: blacksmith corre `cargo run --bin migrate -- <args>`. Producción: ejecutable `migrate` aparte.
- No hay auto-migración al arrancar el servidor.
- Si las migraciones de datos necesitan los modelos de la app, la app debe tener `lib.rs`.

## Detalles de implementación

- El runner valida el Blueprint completo antes de tocar Mongo y reporta todos los errores juntos.
- En `up`, cada `Schema` crea una versión en `migration_schemas`. En `down`, las operaciones se aplican en Mongo y luego se borran las versiones de esa migración (`down` no crea versiones).
- `alter_collection` sin historial (colección creada fuera de migraciones) parte de un esquema vacío y avisa.
- `rename_field` / `drop_field` sobre un campo usado por un índice es error: primero `drop_index`.
- Si `after_up` falla (el esquema ya se aplicó), el runner deshace **solo esa migración** (`down` + `after_down`), avisa y no la registra; las anteriores del batch quedan. Si el deshacer también falla, muestra los dos errores y avisa que la colección puede haber quedado a medias (revisión manual). No aplica a fallos del propio `Schema` ni a `down`/`after_down`.
- `revert` deshace los `rename_field` con datos (`$rename` inverso) y avisa de los `drop_field(.., true)`.
- `rename_collection` falla si el destino ya tiene historial en `migration_schemas`.
- `int().len(32).unsigned()` usa bsonType `long` (así serializa `u32`); `len(64).unsigned()` solo pone `minimum: 0`.

## Ejemplo

```rust
pub struct CreateUsers;

impl Migration for CreateUsers {
    fn migration_id(&self) -> &'static str { "261122_1401_create_users" }
    fn coll_name(&self) -> &'static str { "users" }

    async fn up(&self) -> Result<Schema, ForgeError> {
        Ok(Schema::create_collection(|col| {
            col.id();
            col.string("name").len(120).index();
            col.string("email").unique(UniqueType::Normal);
            col.string("phone").optional().unique(UniqueType::Sparse);
            col.enum_("type_document", &["CC", "CE", "NIT"]);
            col.string("document");
            col.unique("type_document,document", UniqueType::Normal);
            col.foreign_id("company_id").index();
            col.object("profile", |p| {
                p.string("city").optional();
            });
            col.timestamps();
        })
        .validation(Validation::Auto)
        .validation_level(ValidationLevel::Strict))
    }

    async fn down(&self) -> Result<Schema, ForgeError> {
        Ok(Schema::drop_collection())
    }
}
```
