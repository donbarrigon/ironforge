//! `Migrator`: ejecuta, revierte y lista migraciones, aplica cada `Schema` en
//! Mongo y corre los seeds.

use std::collections::HashSet;
use std::future::Future;
use std::time::Instant;

use futures::TryStreamExt;
use mongodb::bson::{Bson, DateTime, Document, doc, to_bson};
use mongodb::error::{Error as MongoError, ErrorKind, WriteFailure};
use mongodb::options::IndexOptions;
use mongodb::{Collection, Database, IndexModel};
use serde_json::json;

use super::blueprint::Blueprint;
use super::index::IndexDef;
use super::migration::DynMigration;
use super::models::{MigrationRecord, SchemaOpKind, SchemaVersion, SeedRecord, SeedResult};
use super::resolve::{Mode, State, resolve};
use super::schema::{Schema, SchemaOp};
use super::seeder::DynSeeder;
use super::validation::{ValidationCfg, ValidationState, resolve_validation};
use crate::db::mongo_model::ODModel;
use crate::db::mongo_odm::{ODMongo, odm};
use crate::{ForgeError, env, log};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Up,
    Down,
}

/// Estado de una migración para `status`.
#[derive(Debug, Clone)]
pub struct MigrationStatus {
    pub migration_id: String,
    /// `Some(batch)` si ya se ejecutó.
    pub batch: Option<i64>,
    /// false = está registrada en la base pero no en la lista de la app.
    pub in_code: bool,
}

/// Estado de un seed para `status`.
#[derive(Debug, Clone)]
pub struct SeederStatus {
    pub seed_id: String,
    /// `None` si nunca ha corrido.
    pub status: Option<SeedResult>,
    pub error: Option<String>,
    pub attempts: i64,
    pub only_dev: bool,
    /// false = está registrado en la base pero no en la lista de la app.
    pub in_code: bool,
}

/// Ejecuta las migraciones y seeds de la app. Requiere `ODMongo::init()` antes.
pub struct Migrator {
    migrations: Vec<Box<dyn DynMigration>>,
    seeds: Vec<Box<dyn DynSeeder>>,
    odm: &'static ODMongo,
}

impl Migrator {
    /// Valida las listas (formato de ids, duplicados) y crea las colecciones
    /// del sistema con sus índices si no existen.
    pub async fn new(
        mut migrations: Vec<Box<dyn DynMigration>>,
        mut seeds: Vec<Box<dyn DynSeeder>>,
    ) -> Result<Self, ForgeError> {
        migrations.sort_by(|a, b| a.id().cmp(b.id()));
        seeds.sort_by(|a, b| a.id().cmp(b.id()));

        let mut errs = check_ids("migration_id", migrations.iter().map(|m| m.id()), "create_users");
        for m in &migrations {
            if m.collection().is_empty() {
                errs.push(format!("[{}]: coll_name() vacío", m.id()));
            }
        }
        errs.extend(check_ids("seed_id", seeds.iter().map(|s| s.id()), "users_admin"));
        if !errs.is_empty() {
            return Err(ForgeError::bad_request().message(errs.join("\n")));
        }

        let migrator = Self {
            migrations,
            seeds,
            odm: odm()?,
        };
        migrator.ensure_system().await?;
        Ok(migrator)
    }

    // ============================================================
    // COMANDOS
    // ============================================================

    /// Ejecuta las pendientes en un batch nuevo. Devuelve cuántas corrió.
    pub async fn migrate(&self) -> Result<usize, ForgeError> {
        self.with_lock(self.do_migrate()).await
    }

    /// `None` revierte el último batch completo; `Some(n)` las últimas `n` migraciones.
    pub async fn rollback(&self, steps: Option<usize>) -> Result<usize, ForgeError> {
        self.with_lock(self.do_rollback(steps)).await
    }

    /// Revierte todas las migraciones.
    pub async fn reset(&self) -> Result<usize, ForgeError> {
        self.with_lock(self.do_rollback(Some(usize::MAX))).await
    }

    /// Borra todas las colecciones de la base (también el registro de seeds) y
    /// ejecuta todas las migraciones; con `seed` corre después los seeds.
    pub async fn fresh(&self, seed: bool) -> Result<usize, ForgeError> {
        self.with_lock(async {
            let n = self.do_fresh().await?;
            if seed {
                self.do_seed(None).await?;
            }
            Ok(n)
        })
        .await
    }

    /// `migrate` + `seed` con un solo lock. Devuelve cuántas migraciones corrió.
    pub async fn migrate_and_seed(&self) -> Result<usize, ForgeError> {
        self.with_lock(async {
            let n = self.do_migrate().await?;
            self.do_seed(None).await?;
            Ok(n)
        })
        .await
    }

    /// `None`: corre los seeds que no han terminado bien (nuevos o con `error`).
    /// `Some(id)`: corre solo ese, aunque ya esté `ok`. Con `app.debug: false`
    /// se saltan los `is_only_dev()`. Devuelve cuántos corrió.
    pub async fn seed(&self, only: Option<&str>) -> Result<usize, ForgeError> {
        self.with_lock(self.do_seed(only)).await
    }

    pub async fn seed_status(&self) -> Result<Vec<SeederStatus>, ForgeError> {
        let records = self.seed_records().await?;
        let mut out: Vec<SeederStatus> = self
            .seeds
            .iter()
            .map(|s| {
                let r = records.iter().find(|r| r.seed_id == s.id());
                SeederStatus {
                    seed_id: s.id().to_string(),
                    status: r.map(|r| r.status),
                    error: r.and_then(|r| r.error.clone()),
                    attempts: r.map_or(0, |r| r.attempts),
                    only_dev: s.only_dev(),
                    in_code: true,
                }
            })
            .collect();
        for r in &records {
            if !self.seeds.iter().any(|s| s.id() == r.seed_id) {
                out.push(SeederStatus {
                    seed_id: r.seed_id.clone(),
                    status: Some(r.status),
                    error: r.error.clone(),
                    attempts: r.attempts,
                    only_dev: false,
                    in_code: false,
                });
            }
        }
        out.sort_by(|a, b| a.seed_id.cmp(&b.seed_id));
        Ok(out)
    }

    pub async fn status(&self) -> Result<Vec<MigrationStatus>, ForgeError> {
        let records = self.records().await?;
        let mut out: Vec<MigrationStatus> = self
            .migrations
            .iter()
            .map(|m| MigrationStatus {
                migration_id: m.id().to_string(),
                batch: records.iter().find(|r| r.migration_id == m.id()).map(|r| r.batch),
                in_code: true,
            })
            .collect();
        for r in &records {
            if self.find(&r.migration_id).is_none() {
                out.push(MigrationStatus {
                    migration_id: r.migration_id.clone(),
                    batch: Some(r.batch),
                    in_code: false,
                });
            }
        }
        out.sort_by(|a, b| a.migration_id.cmp(&b.migration_id));
        Ok(out)
    }

    /// Libera el lock si quedó tomado (ej. el proceso murió a la mitad).
    /// Devuelve true si había un lock.
    pub async fn unlock(&self) -> Result<bool, ForgeError> {
        let res = self
            .lock_coll()
            .delete_one(doc! { "_id": "lock" })
            .await
            .map_err(|e| db_err("migration::unlock", "No se pudo liberar el lock", e))?;
        Ok(res.deleted_count > 0)
    }

    // ============================================================
    // EJECUCIÓN
    // ============================================================

    async fn do_migrate(&self) -> Result<usize, ForgeError> {
        let ran: HashSet<String> = self.records().await?.into_iter().map(|r| r.migration_id).collect();
        let pending: Vec<&dyn DynMigration> = self
            .migrations
            .iter()
            .map(|m| m.as_ref())
            .filter(|m| !ran.contains(m.id()))
            .collect();
        if pending.is_empty() {
            println!("Nada que migrar.");
            return Ok(0);
        }

        let batch = self.last_batch().await? + 1;
        for m in &pending {
            let start = Instant::now();
            println!("Migrando:    {}", m.id());
            self.run_up(*m, batch).await.map_err(|e| with_context(m.id(), e))?;
            println!("Migrado:     {} ({} ms)", m.id(), start.elapsed().as_millis());
        }
        Ok(pending.len())
    }

    async fn run_up(&self, m: &dyn DynMigration, batch: i64) -> Result<(), ForgeError> {
        let schema = m.run_up().await?;
        self.apply(m, schema, batch, Dir::Up).await?;
        if let Err(e) = m.run_after_up().await {
            return Err(self.undo_failed_up(m, batch, e).await);
        }
        let record = MigrationRecord {
            id: None,
            migration_id: m.id().to_string(),
            batch,
            ran_at: DateTime::now(),
        };
        self.records_coll()
            .insert_one(&record)
            .await
            .map_err(|e| db_err("migration::run_up", "No se pudo registrar la migración", e))?;
        Ok(())
    }

    /// `after_up` falló con el esquema ya aplicado: deshace solo esta migración
    /// (`down` + `after_down`) para que quede como si no hubiera corrido.
    /// Si el deshacer también falla, devuelve los dos errores.
    async fn undo_failed_up(&self, m: &dyn DynMigration, batch: i64, mut e: ForgeError) -> ForgeError {
        let coll = m.collection();
        println!("  ⚠ [{coll}] after_up falló: se deshace solo esta migración");
        let undo = async {
            let schema = m.run_down().await?;
            self.apply(m, schema, batch, Dir::Down).await?;
            m.run_after_down().await
        }
        .await;

        match undo {
            Ok(()) => {
                log::warning(
                    format!("[{}] after_up falló y se deshizo la migración", m.id()),
                    Some(json!({ "mod": "migration::run_up", "error": e.message })),
                );
                e.message = format!(
                    "after_up: {}\n  ↺ se deshizo la migración ([{coll}] quedó como antes): revísala y vuelve a correr migrate",
                    e.message
                );
            }
            Err(down) => {
                log::error(
                    format!("[{}] after_up falló y el down también", m.id()),
                    Some(json!({ "mod": "migration::run_up", "error": e.message, "down_error": down.message })),
                );
                e.message = format!(
                    "after_up: {}\n  ✗ el down también falló: {}\n  ⚠ [{coll}] puede haber quedado a medias: revísala a mano (la migración no quedó registrada)",
                    e.message, down.message
                );
            }
        }
        e
    }

    async fn do_rollback(&self, steps: Option<usize>) -> Result<usize, ForgeError> {
        let mut records = self.records().await?;
        records.reverse();
        let targets: Vec<MigrationRecord> = match steps {
            Some(n) => records.into_iter().take(n).collect(),
            None => match records.first().map(|r| r.batch) {
                Some(last) => records.into_iter().take_while(|r| r.batch == last).collect(),
                None => Vec::new(),
            },
        };
        if targets.is_empty() {
            println!("Nada que revertir.");
            return Ok(0);
        }

        for record in &targets {
            let id = record.migration_id.as_str();
            let m = self.find(id).ok_or_else(|| {
                ForgeError::bad_request().message(format!(
                    "[{id}] está registrada en la base pero no en la lista de migraciones de la app"
                ))
            })?;
            let start = Instant::now();
            println!("Revirtiendo: {id}");
            self.run_down(m, record.batch).await.map_err(|e| with_context(id, e))?;
            println!("Revertido:   {id} ({} ms)", start.elapsed().as_millis());
        }
        Ok(targets.len())
    }

    async fn run_down(&self, m: &dyn DynMigration, batch: i64) -> Result<(), ForgeError> {
        let schema = m.run_down().await?;
        self.apply(m, schema, batch, Dir::Down).await?;
        m.run_after_down().await?;
        self.records_coll()
            .delete_one(doc! { "migration_id": m.id() })
            .await
            .map_err(|e| {
                db_err(
                    "migration::run_down",
                    "No se pudo borrar el registro de la migración",
                    e,
                )
            })?;
        Ok(())
    }

    async fn do_fresh(&self) -> Result<usize, ForgeError> {
        let lock = lock_name();
        let names = self
            .db()
            .list_collection_names()
            .await
            .map_err(|e| db_err("migration::fresh", "No se pudieron listar las colecciones", e))?;
        for name in names.iter().filter(|n| !n.starts_with("system.") && **n != lock) {
            println!("Eliminando:  {name}");
            self.db()
                .collection::<Document>(name)
                .drop()
                .await
                .map_err(|e| db_err("migration::fresh", format!("No se pudo eliminar [{name}]"), e))?;
        }
        self.ensure_system().await?;
        self.do_migrate().await
    }

    // ============================================================
    // SEEDS
    // ============================================================

    async fn do_seed(&self, only: Option<&str>) -> Result<usize, ForgeError> {
        let dev = env().app.debug;
        let targets: Vec<&dyn DynSeeder> = match only {
            Some(id) => {
                let s = self
                    .seeds
                    .iter()
                    .find(|s| s.id() == id)
                    .ok_or_else(|| bad(format!("[{id}] no está en la lista de seeds de la app")))?;
                if s.only_dev() && !dev {
                    return Err(bad(format!(
                        "[{id}] es solo de desarrollo (is_only_dev) y app.debug es false"
                    )));
                }
                vec![s.as_ref()]
            }
            None => {
                let done: HashSet<String> = self
                    .seed_records()
                    .await?
                    .into_iter()
                    .filter(|r| r.status == SeedResult::Ok)
                    .map(|r| r.seed_id)
                    .collect();
                self.seeds
                    .iter()
                    .filter(|s| !done.contains(s.id()))
                    .map(|s| s.as_ref())
                    .collect()
            }
        };
        if targets.is_empty() {
            println!("Nada que sembrar.");
            return Ok(0);
        }

        let mut ran = 0;
        for s in &targets {
            if s.only_dev() && !dev {
                println!("Omitido:     {} (solo dev)", s.id());
                continue;
            }
            let start = Instant::now();
            println!("Sembrando:   {}", s.id());
            if let Err(e) = s.run_seed().await {
                return Err(self.seed_failed(s.id(), e).await);
            }
            self.save_seed(s.id(), SeedResult::Ok, None).await?;
            println!("Sembrado:    {} ({} ms)", s.id(), start.elapsed().as_millis());
            ran += 1;
        }
        Ok(ran)
    }

    /// Registra el fallo (para que vuelva a correr) y arma el mensaje con la advertencia.
    async fn seed_failed(&self, id: &str, mut e: ForgeError) -> ForgeError {
        log::error(
            format!("[{id}] el seed falló"),
            Some(json!({ "mod": "migration::seed", "error": e.message })),
        );
        let saved = self.save_seed(id, SeedResult::Error, Some(&e.message)).await;
        e.message = format!(
            "[{id}] {}\n  ⚠ el seed puede haber quedado a medias: revísalo a mano",
            e.message
        );
        match saved {
            Ok(()) => e
                .message
                .push_str("\n  ↻ quedó registrado como error: se vuelve a correr en el próximo seed"),
            Err(save) => e
                .message
                .push_str(&format!("\n  ✗ tampoco se pudo registrar el fallo: {}", save.message)),
        }
        e
    }

    async fn save_seed(&self, id: &str, status: SeedResult, error: Option<&str>) -> Result<(), ForgeError> {
        let error = error.map_or(Bson::Null, |e| Bson::String(e.to_string()));
        let status = to_bson(&status).unwrap_or(Bson::Null);
        self.seeds_coll()
            .update_one(
                doc! { "seed_id": id },
                doc! {
                    "$set": { "status": status, "error": error, "ran_at": DateTime::now() },
                    "$inc": { "attempts": 1_i64 },
                },
            )
            .upsert(true)
            .await
            .map_err(|e| db_err("migration::seed", format!("No se pudo registrar el seed [{id}]"), e))?;
        Ok(())
    }

    async fn seed_records(&self) -> Result<Vec<SeedRecord>, ForgeError> {
        self.seeds_coll()
            .find(doc! {})
            .sort(doc! { "seed_id": 1 })
            .await
            .map_err(|e| db_err("migration::seed_records", "No se pudieron leer los seeds", e))?
            .try_collect()
            .await
            .map_err(|e| db_err("migration::seed_records", "No se pudieron leer los seeds", e))
    }

    // ============================================================
    // APLICAR SCHEMA
    // ============================================================

    async fn apply(&self, m: &dyn DynMigration, schema: Schema, batch: i64, dir: Dir) -> Result<(), ForgeError> {
        let Schema { op, cfg, errors } = schema;
        if !errors.is_empty() {
            return Err(schema_err(m.collection(), errors));
        }
        let coll = m.collection();
        let id = m.id();
        match (op, dir) {
            (SchemaOp::None, _) => Ok(()),
            (SchemaOp::Create(bp), dir) => self.create(coll, id, bp, &cfg, batch, dir).await,
            (SchemaOp::Alter(bp), dir) => self.alter(coll, id, bp, &cfg, batch, dir).await,
            (SchemaOp::Rename { from, to }, Dir::Up) => self.rename_up(coll, id, &from, &to, batch).await,
            (SchemaOp::Rename { from, to }, Dir::Down) => self.rename_down(coll, id, &from, &to).await,
            (SchemaOp::Drop, dir) => self.drop(coll, id, batch, dir).await,
            (SchemaOp::Revert, Dir::Up) => Err(bad("Schema::revert() solo se usa en down")),
            (SchemaOp::Revert, Dir::Down) => self.revert(coll, id).await,
        }
    }

    async fn create(
        &self,
        coll: &str,
        id: &str,
        bp: Blueprint,
        cfg: &ValidationCfg,
        batch: i64,
        dir: Dir,
    ) -> Result<(), ForgeError> {
        if self.exists(coll).await? {
            return Err(bad(format!(
                "la colección [{coll}] ya existe: create_collection solo crea, usa alter_collection"
            )));
        }
        let resolved = resolve(&State::default(), bp, Mode::Create).map_err(|e| schema_err(coll, e))?;
        let validation =
            resolve_validation(cfg, None, &resolved.state.fields, false).map_err(|e| schema_err(coll, vec![e]))?;
        warn(coll, &resolved.warnings);

        let db = self.db();
        let mut action = db.create_collection(coll);
        if let Some(validator) = &validation.validator {
            action = action.validator(validator.clone());
            if let Some(level) = &validation.level {
                action = action.validation_level(level.clone());
            }
            if let Some(act) = &validation.action {
                action = action.validation_action(act.clone());
            }
        }
        action
            .await
            .map_err(|e| db_err("migration::create", format!("No se pudo crear [{coll}]"), e))?;
        self.sync_indexes(coll, &[], &resolved.state.indexes, Phase::Create)
            .await?;

        match dir {
            Dir::Up => {
                let version = self
                    .new_version(coll, id, batch, SchemaOpKind::Create, resolved.state, validation)
                    .await?;
                self.insert_version(version).await
            }
            Dir::Down => self.delete_versions(id).await,
        }
    }

    async fn alter(
        &self,
        coll: &str,
        id: &str,
        bp: Blueprint,
        cfg: &ValidationCfg,
        batch: i64,
        dir: Dir,
    ) -> Result<(), ForgeError> {
        if !self.exists(coll).await? {
            return Err(bad(format!(
                "la colección [{coll}] no existe: créala con create_collection"
            )));
        }
        let base_version = self.latest(coll).await?;
        if base_version.is_none() {
            warn(
                coll,
                &["sin historial en migration_schemas: se parte de un esquema vacío".to_string()],
            );
        }
        let base = base_version.as_ref().map(state_of).unwrap_or_default();
        let resolved = resolve(&base, bp, Mode::Alter).map_err(|e| schema_err(coll, e))?;
        let validation = resolve_validation(
            cfg,
            base_version.as_ref().map(|v| &v.validation),
            &resolved.state.fields,
            true,
        )
        .map_err(|e| schema_err(coll, vec![e]))?;
        warn(coll, &resolved.warnings);

        self.sync_indexes(coll, &base.indexes, &resolved.state.indexes, Phase::Drop)
            .await?;
        for r in resolved.renamed.iter().filter(|r| r.data) {
            self.rename_data(coll, &r.from, &r.to).await?;
        }
        for d in resolved.dropped.iter().filter(|d| d.data) {
            self.coll(coll)
                .update_many(
                    doc! { &d.name: { "$exists": true } },
                    doc! { "$unset": { &d.name: "" } },
                )
                .await
                .map_err(|e| {
                    db_err(
                        "migration::alter",
                        format!("No se pudo quitar [{}] de los documentos", d.name),
                        e,
                    )
                })?;
        }
        self.sync_indexes(coll, &base.indexes, &resolved.state.indexes, Phase::Create)
            .await?;
        self.coll_mod(coll, &validation).await?;

        match dir {
            Dir::Up => {
                let mut version = self
                    .new_version(coll, id, batch, SchemaOpKind::Alter, resolved.state, validation)
                    .await?;
                version.renamed_fields = resolved.renamed;
                version.dropped_fields = resolved.dropped;
                self.insert_version(version).await
            }
            Dir::Down => self.delete_versions(id).await,
        }
    }

    async fn rename_up(&self, coll: &str, id: &str, from: &str, to: &str, batch: i64) -> Result<(), ForgeError> {
        if to != coll {
            return Err(bad(format!(
                "rename_collection en up: coll_name() [{coll}] debe ser el nombre nuevo [{to}]"
            )));
        }
        self.check_rename(from, to).await?;
        if self.latest(to).await?.is_some() {
            return Err(bad(format!("[{to}] ya tiene historial en migration_schemas")));
        }
        self.rename_physical(from, to).await?;
        self.move_history(from, to).await?;

        let previous = self.latest(to).await?;
        let state = previous.as_ref().map(state_of).unwrap_or_default();
        let validation = previous.map(|v| v.validation).unwrap_or_default();
        let mut version = self
            .new_version(to, id, batch, SchemaOpKind::Rename, state, validation)
            .await?;
        version.renamed_from = Some(from.to_string());
        self.insert_version(version).await
    }

    async fn rename_down(&self, coll: &str, id: &str, from: &str, to: &str) -> Result<(), ForgeError> {
        if from != coll {
            return Err(bad(format!(
                "rename_collection en down: coll_name() [{coll}] debe ser el nombre actual [{from}]"
            )));
        }
        self.check_rename(from, to).await?;
        self.rename_physical(from, to).await?;
        self.delete_versions(id).await?;
        self.move_history(from, to).await
    }

    async fn drop(&self, coll: &str, id: &str, batch: i64, dir: Dir) -> Result<(), ForgeError> {
        let exists = self.exists(coll).await?;
        match dir {
            Dir::Up => {
                if !exists {
                    return Err(bad(format!("la colección [{coll}] no existe")));
                }
                self.drop_physical(coll).await?;
                let version = self
                    .new_version(
                        coll,
                        id,
                        batch,
                        SchemaOpKind::Drop,
                        State::default(),
                        ValidationState::default(),
                    )
                    .await?;
                self.insert_version(version).await
            }
            Dir::Down => {
                if exists {
                    self.drop_physical(coll).await?;
                }
                self.delete_versions(id).await
            }
        }
    }

    async fn revert(&self, coll: &str, id: &str) -> Result<(), ForgeError> {
        let versions: Vec<SchemaVersion> = self
            .versions_coll()
            .find(doc! { "collection": coll })
            .sort(doc! { "version": -1 })
            .limit(2)
            .await
            .map_err(|e| db_err("migration::revert", "No se pudo leer migration_schemas", e))?
            .try_collect()
            .await
            .map_err(|e| db_err("migration::revert", "No se pudo leer migration_schemas", e))?;

        let Some(current) = versions.first() else {
            return Err(bad(format!(
                "revert(): [{coll}] no tiene historial en migration_schemas"
            )));
        };
        if current.migration_id != id || current.op != SchemaOpKind::Alter {
            return Err(bad(format!(
                "revert(): la última versión de [{coll}] es {:?} de [{}], solo se revierte un alter de esta migración",
                current.op, current.migration_id
            )));
        }
        let cur = state_of(current);
        let prev = versions.get(1).map(state_of).unwrap_or_default();
        let prev_validation = versions.get(1).map(|v| v.validation.clone()).unwrap_or_default();

        self.sync_indexes(coll, &cur.indexes, &prev.indexes, Phase::Drop)
            .await?;
        for r in current.renamed_fields.iter().rev().filter(|r| r.data) {
            self.rename_data(coll, &r.to, &r.from).await?;
        }
        let lost: Vec<String> = current
            .dropped_fields
            .iter()
            .filter(|d| d.data)
            .map(|d| format!("los datos de [{}] borrados con drop_field no se recuperan", d.name))
            .collect();
        warn(coll, &lost);
        self.sync_indexes(coll, &cur.indexes, &prev.indexes, Phase::Create)
            .await?;
        self.coll_mod(coll, &prev_validation).await?;
        self.delete_versions(id).await
    }

    // ============================================================
    // MONGO
    // ============================================================

    fn db(&self) -> Database {
        self.odm.db()
    }

    fn coll(&self, name: &str) -> Collection<Document> {
        self.db().collection(name)
    }

    fn records_coll(&self) -> Collection<MigrationRecord> {
        self.db().collection(MigrationRecord::coll_name())
    }

    fn versions_coll(&self) -> Collection<SchemaVersion> {
        self.db().collection(SchemaVersion::coll_name())
    }

    fn seeds_coll(&self) -> Collection<SeedRecord> {
        self.db().collection(SeedRecord::coll_name())
    }

    fn lock_coll(&self) -> Collection<Document> {
        self.db().collection(&lock_name())
    }

    fn find(&self, id: &str) -> Option<&dyn DynMigration> {
        self.migrations.iter().find(|m| m.id() == id).map(|m| m.as_ref())
    }

    async fn ensure_system(&self) -> Result<(), ForgeError> {
        let unique = IndexModel::builder()
            .keys(doc! { "migration_id": 1 })
            .options(IndexOptions::builder().unique(true).build())
            .build();
        self.records_coll().create_index(unique).await.map_err(|e| {
            db_err(
                "migration::ensure_system",
                "No se pudo preparar la colección de migraciones",
                e,
            )
        })?;

        let indexes = [
            IndexModel::builder()
                .keys(doc! { "collection": 1, "version": -1 })
                .build(),
            IndexModel::builder().keys(doc! { "migration_id": 1 }).build(),
        ];
        self.versions_coll()
            .create_indexes(indexes)
            .await
            .map_err(|e| db_err("migration::ensure_system", "No se pudo preparar migration_schemas", e))?;

        let unique = IndexModel::builder()
            .keys(doc! { "seed_id": 1 })
            .options(IndexOptions::builder().unique(true).build())
            .build();
        self.seeds_coll().create_index(unique).await.map_err(|e| {
            db_err(
                "migration::ensure_system",
                "No se pudo preparar la colección de seeds",
                e,
            )
        })?;
        Ok(())
    }

    async fn with_lock<T>(&self, work: impl Future<Output = Result<T, ForgeError>>) -> Result<T, ForgeError> {
        let lock = doc! { "_id": "lock", "locked_at": DateTime::now(), "pid": std::process::id() as i64 };
        if let Err(e) = self.lock_coll().insert_one(lock).await {
            if is_duplicate(&e) {
                return Err(ForgeError::conflict().message(
                    "Hay otra migración en curso. Si no es así (el proceso murió), libera el lock con el comando `unlock`",
                ));
            }
            return Err(db_err("migration::lock", "No se pudo tomar el lock", e));
        }
        let result = work.await;
        let released = self.unlock().await;
        let value = result?;
        released?;
        Ok(value)
    }

    async fn records(&self) -> Result<Vec<MigrationRecord>, ForgeError> {
        self.records_coll()
            .find(doc! {})
            .sort(doc! { "batch": 1, "migration_id": 1 })
            .await
            .map_err(|e| db_err("migration::records", "No se pudieron leer las migraciones", e))?
            .try_collect()
            .await
            .map_err(|e| db_err("migration::records", "No se pudieron leer las migraciones", e))
    }

    async fn last_batch(&self) -> Result<i64, ForgeError> {
        let last = self
            .records_coll()
            .find_one(doc! {})
            .sort(doc! { "batch": -1 })
            .await
            .map_err(|e| db_err("migration::last_batch", "No se pudo leer el último batch", e))?;
        Ok(last.map_or(0, |r| r.batch))
    }

    async fn exists(&self, coll: &str) -> Result<bool, ForgeError> {
        let names = self
            .db()
            .list_collection_names()
            .filter(doc! { "name": coll })
            .await
            .map_err(|e| db_err("migration::exists", "No se pudieron listar las colecciones", e))?;
        Ok(!names.is_empty())
    }

    async fn latest(&self, coll: &str) -> Result<Option<SchemaVersion>, ForgeError> {
        self.versions_coll()
            .find_one(doc! { "collection": coll })
            .sort(doc! { "version": -1 })
            .await
            .map_err(|e| db_err("migration::latest", "No se pudo leer migration_schemas", e))
    }

    async fn new_version(
        &self,
        coll: &str,
        id: &str,
        batch: i64,
        op: SchemaOpKind,
        state: State,
        validation: ValidationState,
    ) -> Result<SchemaVersion, ForgeError> {
        let version = self.latest(coll).await?.map_or(0, |v| v.version) + 1;
        Ok(SchemaVersion {
            id: None,
            collection: coll.to_string(),
            migration_id: id.to_string(),
            batch,
            version,
            op,
            renamed_from: None,
            fields: state.fields,
            indexes: state.indexes,
            validation,
            renamed_fields: Vec::new(),
            dropped_fields: Vec::new(),
            created_at: DateTime::now(),
        })
    }

    async fn insert_version(&self, version: SchemaVersion) -> Result<(), ForgeError> {
        self.versions_coll().insert_one(&version).await.map_err(|e| {
            db_err(
                "migration::insert_version",
                "No se pudo guardar la versión del esquema",
                e,
            )
        })?;
        Ok(())
    }

    async fn delete_versions(&self, id: &str) -> Result<(), ForgeError> {
        self.versions_coll()
            .delete_many(doc! { "migration_id": id })
            .await
            .map_err(|e| {
                db_err(
                    "migration::delete_versions",
                    "No se pudo borrar la versión del esquema",
                    e,
                )
            })?;
        Ok(())
    }

    async fn move_history(&self, from: &str, to: &str) -> Result<(), ForgeError> {
        self.versions_coll()
            .update_many(doc! { "collection": from }, doc! { "$set": { "collection": to } })
            .await
            .map_err(|e| db_err("migration::move_history", "No se pudo mover el historial", e))?;
        Ok(())
    }

    async fn check_rename(&self, from: &str, to: &str) -> Result<(), ForgeError> {
        if !self.exists(from).await? {
            return Err(bad(format!("rename_collection: [{from}] no existe")));
        }
        if self.exists(to).await? {
            return Err(bad(format!("rename_collection: [{to}] ya existe")));
        }
        Ok(())
    }

    async fn rename_physical(&self, from: &str, to: &str) -> Result<(), ForgeError> {
        let db = &self.odm.db_name;
        self.odm
            .client
            .database("admin")
            .run_command(doc! { "renameCollection": format!("{db}.{from}"), "to": format!("{db}.{to}") })
            .await
            .map_err(|e| {
                db_err(
                    "migration::rename",
                    format!("No se pudo renombrar [{from}] a [{to}]"),
                    e,
                )
            })?;
        Ok(())
    }

    async fn drop_physical(&self, coll: &str) -> Result<(), ForgeError> {
        self.coll(coll)
            .drop()
            .await
            .map_err(|e| db_err("migration::drop", format!("No se pudo eliminar [{coll}]"), e))
    }

    async fn rename_data(&self, coll: &str, from: &str, to: &str) -> Result<(), ForgeError> {
        self.coll(coll)
            .update_many(doc! { from: { "$exists": true } }, doc! { "$rename": { from: to } })
            .await
            .map_err(|e| {
                db_err(
                    "migration::rename_field",
                    format!("No se pudo renombrar [{from}] a [{to}]"),
                    e,
                )
            })?;
        Ok(())
    }

    /// `Phase::Drop`: borra los índices de `from` que no están (iguales) en `to`.
    /// `Phase::Create`: crea los de `to` que no están (iguales) en `from`.
    async fn sync_indexes(
        &self,
        coll: &str,
        from: &[IndexDef],
        to: &[IndexDef],
        phase: Phase,
    ) -> Result<(), ForgeError> {
        match phase {
            Phase::Drop => {
                for idx in from.iter().filter(|i| !to.contains(i)) {
                    self.coll(coll).drop_index(&idx.name).await.map_err(|e| {
                        db_err(
                            "migration::indexes",
                            format!("No se pudo eliminar el índice [{}]", idx.name),
                            e,
                        )
                    })?;
                }
            }
            Phase::Create => {
                let models = to
                    .iter()
                    .filter(|i| !from.contains(i))
                    .map(|i| i.model())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(bad)?;
                if !models.is_empty() {
                    self.coll(coll).create_indexes(models).await.map_err(|e| {
                        db_err(
                            "migration::indexes",
                            format!("No se pudieron crear los índices de [{coll}]"),
                            e,
                        )
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Aplica el validador (o lo quita si no hay).
    async fn coll_mod(&self, coll: &str, v: &ValidationState) -> Result<(), ForgeError> {
        let mut cmd = doc! { "collMod": coll };
        match &v.validator {
            Some(validator) => {
                cmd.insert("validator", validator.clone());
                cmd.insert("validationLevel", enum_bson(&v.level, "strict"));
                cmd.insert("validationAction", enum_bson(&v.action, "error"));
            }
            None => {
                cmd.insert("validator", Document::new());
                cmd.insert("validationLevel", "strict");
                cmd.insert("validationAction", "error");
            }
        }
        self.db().run_command(cmd).await.map_err(|e| {
            db_err(
                "migration::coll_mod",
                format!("No se pudo aplicar el validador de [{coll}]"),
                e,
            )
        })?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Drop,
    Create,
}

// ─── Helpers ────────────────────────────────────────────────────────────────

fn lock_name() -> String {
    format!("{}_lock", env().db.migrations_collection)
}

fn state_of(v: &SchemaVersion) -> State {
    State {
        fields: v.fields.clone(),
        indexes: v.indexes.clone(),
    }
}

/// Formato y duplicados de una lista ya ordenada.
fn check_ids<'a>(label: &str, ids: impl Iterator<Item = &'a str>, example: &str) -> Vec<String> {
    let mut errs = Vec::new();
    let mut prev: Option<&str> = None;
    for id in ids {
        if prev == Some(id) {
            errs.push(format!("{label} duplicado: [{id}]"));
        }
        if !valid_id(id) {
            errs.push(format!(
                "{label} inválido: [{id}], formato yymmdd_hhNN_nombre (ej. 261122_1401_{example})"
            ));
        }
        prev = Some(id);
    }
    errs
}

/// `yymmdd_hhNN_nombre`
fn valid_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() > 12
        && b[..6].iter().all(u8::is_ascii_digit)
        && b[6] == b'_'
        && b[7..11].iter().all(u8::is_ascii_digit)
        && b[11] == b'_'
        && b[12..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

fn is_duplicate(e: &MongoError) -> bool {
    matches!(&*e.kind, ErrorKind::Write(WriteFailure::WriteError(w)) if w.code == 11000)
}

fn enum_bson<T: serde::Serialize>(value: &Option<T>, default: &str) -> Bson {
    value
        .as_ref()
        .and_then(|v| to_bson(v).ok())
        .unwrap_or_else(|| Bson::String(default.into()))
}

fn bad(msg: impl Into<String>) -> ForgeError {
    ForgeError::bad_request().message(msg)
}

fn schema_err(coll: &str, errs: Vec<String>) -> ForgeError {
    bad(format!("esquema de [{coll}]:\n  - {}", errs.join("\n  - ")))
}

fn db_err(module: &str, msg: impl Into<String>, e: MongoError) -> ForgeError {
    let msg = msg.into();
    log::error(&msg, Some(json!({ "mod": module, "error": e.to_string() })));
    ForgeError::internal().message(format!("{msg}: {e}")).caused_by(e)
}

fn with_context(id: &str, mut e: ForgeError) -> ForgeError {
    e.message = format!("[{id}] {}", e.message);
    e
}

fn warn(coll: &str, warnings: &[String]) {
    for w in warnings {
        println!("  ⚠ [{coll}] {w}");
        log::warning(format!("[{coll}] {w}"), Some(json!({ "mod": "migration" })));
    }
}

#[cfg(test)]
mod tests {
    use super::{check_ids, valid_id};

    #[test]
    fn ids_duplicados_e_invalidos() {
        let ids = ["261122_1501_a", "261122_1501_a", "261122_1502_B"];
        let errs = check_ids("seed_id", ids.into_iter(), "users_admin");
        assert_eq!(errs.len(), 2, "{errs:?}");
        assert!(errs[0].contains("duplicado"));
        assert!(errs[1].contains("inválido"));
    }

    #[test]
    fn formato_de_id() {
        assert!(valid_id("261122_1401_create_users"));
        assert!(!valid_id("2611221401_create_users"));
        assert!(!valid_id("261122_1401_"));
        assert!(!valid_id("261122_1401_CreateUsers"));
        assert!(!valid_id("m261122_1401_create_users"));
    }
}
