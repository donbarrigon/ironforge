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
use super::models::{MigrationOp, MigrationRecord, SchemaOpKind, SchemaVersion, SeedRecord, SeedResult};
use super::plan::{Step, applied, last_ops, pending_steps, rollback_steps, validate};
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
    /// `None` si no está en el código.
    pub collection: Option<String>,
    /// Última operación registrada: `Some(Up)` = ejecutada; `None` o
    /// `Some(Down)` = pendiente.
    pub last_op: Option<MigrationOp>,
    /// Batch de la última operación.
    pub batch: Option<i64>,
    pub ran_at: Option<DateTime>,
    /// false = está registrada en la base pero no en la lista de la app.
    pub in_code: bool,
}

impl MigrationStatus {
    pub fn is_applied(&self) -> bool {
        self.last_op == Some(MigrationOp::Up)
    }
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

    // Los comandos que aceptan `seeds` corren los seeds al final con el mismo
    // lock: `None` = no corre seeds, `Some(&[])` = los pendientes (ver `seed`),
    // `Some(ids)` = solo esos.

    /// Ejecuta las pendientes en un batch nuevo. Devuelve cuántas corrió.
    pub async fn migrate(&self, seeds: Option<&[String]>) -> Result<usize, ForgeError> {
        self.with_lock(async {
            let n = self.do_migrate().await?;
            self.then_seed(seeds).await?;
            Ok(n)
        })
        .await
    }

    /// Ejecuta los pasos en el orden dado (`Up` exige que esté pendiente,
    /// `Down` que esté ejecutada), todos en un batch nuevo. El plan completo se
    /// valida antes de ejecutar nada. Devuelve cuántos pasos corrió.
    pub async fn run(&self, steps: &[Step], seeds: Option<&[String]>) -> Result<usize, ForgeError> {
        self.with_lock(async {
            let n = self.run_steps(steps, "Nada que ejecutar.").await?;
            self.then_seed(seeds).await?;
            Ok(n)
        })
        .await
    }

    /// `None` revierte el último batch completo; `Some(n)` las últimas `n` migraciones.
    /// Devuelve cuántas revirtió.
    pub async fn rollback(&self, steps: Option<usize>) -> Result<usize, ForgeError> {
        self.with_lock(self.do_rollback(steps)).await
    }

    /// Revierte todas las migraciones.
    pub async fn reset(&self) -> Result<usize, ForgeError> {
        self.with_lock(self.do_rollback(Some(usize::MAX))).await
    }

    /// Revierte todas y vuelve a ejecutar todas, en un solo plan (validado
    /// completo antes de empezar) y un solo batch. Devuelve cuántos pasos corrió.
    pub async fn refresh(&self, seeds: Option<&[String]>) -> Result<usize, ForgeError> {
        self.with_lock(async {
            let records = self.records().await?;
            let mut steps = rollback_steps(&applied(&records), Some(usize::MAX));
            steps.extend(self.migrations.iter().map(|m| Step::Up(m.id().to_string())));
            let n = self.run_steps(&steps, "Nada que refrescar.").await?;
            self.then_seed(seeds).await?;
            Ok(n)
        })
        .await
    }

    /// Borra todas las colecciones de la base (también los registros de
    /// migraciones y seeds) y ejecuta todas las migraciones.
    pub async fn fresh(&self, seeds: Option<&[String]>) -> Result<usize, ForgeError> {
        self.with_lock(async {
            let n = self.do_fresh().await?;
            self.then_seed(seeds).await?;
            Ok(n)
        })
        .await
    }

    /// `[]`: corre los seeds que no han terminado bien (nuevos o con `error`)
    /// y salta los `is_only_dev()` con `app.debug: false`.
    /// `ids`: corre solo esos, en ese orden, aunque ya estén `ok`.
    /// Devuelve cuántos corrió.
    pub async fn seed(&self, ids: &[String]) -> Result<usize, ForgeError> {
        self.with_lock(self.do_seed(ids)).await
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
        let last = last_ops(&records);
        let status = |id: &str, in_code: bool| {
            let r = last.get(id);
            MigrationStatus {
                migration_id: id.to_string(),
                collection: self.find(id).map(|m| m.collection().to_string()),
                last_op: r.map(|r| r.op),
                batch: r.map(|r| r.batch),
                ran_at: r.map(|r| r.ran_at),
                in_code,
            }
        };
        let mut out: Vec<MigrationStatus> = self.migrations.iter().map(|m| status(m.id(), true)).collect();
        for id in last.keys() {
            if self.find(id).is_none() {
                out.push(status(id, false));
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
        let records = self.records().await?;
        let steps = pending_steps(self.migrations.iter().map(|m| m.id()), &applied(&records));
        self.run_steps(&steps, "Nada que migrar.").await
    }

    async fn do_rollback(&self, steps: Option<usize>) -> Result<usize, ForgeError> {
        let records = self.records().await?;
        let steps = rollback_steps(&applied(&records), steps);
        self.run_steps(&steps, "Nada que revertir.").await
    }

    /// Valida el plan completo y lo ejecuta en orden en un batch nuevo. Se
    /// detiene en el primer error: lo que ya corrió queda hecho y registrado.
    async fn run_steps(&self, steps: &[Step], nothing: &str) -> Result<usize, ForgeError> {
        if steps.is_empty() {
            println!("{nothing}");
            return Ok(0);
        }
        let records = self.records().await?;
        validate(steps, &applied(&records), |id| self.find(id).map(|m| m.collection())).map_err(|errs| {
            bad(format!(
                "no se ejecutó nada, el plan tiene errores:\n  - {}",
                errs.join("\n  - ")
            ))
        })?;

        let batch = records.iter().map(|r| r.batch).max().unwrap_or(0) + 1;
        let mut seq = records.iter().map(|r| r.seq).max().unwrap_or(0);
        for step in steps {
            let id = step.id();
            let m = self
                .find(id)
                .ok_or_else(|| bad(format!("[{id}] no está en la lista de migraciones de la app")))?;
            seq += 1;
            let start = Instant::now();
            match step {
                Step::Up(_) => {
                    println!("Migrando:    m{id}");
                    self.run_up(m, batch, seq).await.map_err(|e| with_context(id, e))?;
                    println!("Migrado:     m{id} ({} ms)", start.elapsed().as_millis());
                }
                Step::Down(_) => {
                    println!("Revirtiendo: m{id}");
                    self.run_down(m, batch, seq).await.map_err(|e| with_context(id, e))?;
                    println!("Revertido:   m{id} ({} ms)", start.elapsed().as_millis());
                }
            }
        }
        Ok(steps.len())
    }

    async fn run_up(&self, m: &dyn DynMigration, batch: i64, seq: i64) -> Result<(), ForgeError> {
        let schema = m.run_up().await?;
        self.apply(m, schema, batch, Dir::Up).await?;
        if let Err(e) = m.run_after_up().await {
            return Err(self.undo_failed_up(m, batch, e).await);
        }
        self.save_record(m.id(), MigrationOp::Up, batch, seq).await
    }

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

    async fn run_down(&self, m: &dyn DynMigration, batch: i64, seq: i64) -> Result<(), ForgeError> {
        let schema = m.run_down().await?;
        self.apply(m, schema, batch, Dir::Down).await?;
        m.run_after_down().await?;
        self.save_record(m.id(), MigrationOp::Down, batch, seq).await
    }

    async fn save_record(&self, id: &str, op: MigrationOp, batch: i64, seq: i64) -> Result<(), ForgeError> {
        let record = MigrationRecord {
            id: None,
            migration_id: id.to_string(),
            op,
            batch,
            seq,
            ran_at: DateTime::now(),
        };
        self.records_coll()
            .insert_one(&record)
            .await
            .map_err(|e| db_err("migration::save_record", "No se pudo registrar la migración", e))?;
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

    async fn then_seed(&self, seeds: Option<&[String]>) -> Result<(), ForgeError> {
        if let Some(ids) = seeds {
            self.do_seed(ids).await?;
        }
        Ok(())
    }

    async fn do_seed(&self, only: &[String]) -> Result<usize, ForgeError> {
        let dev = env().app.debug;
        let targets: Vec<&dyn DynSeeder> = if !only.is_empty() {
            // Se valida toda la lista antes de correr ninguno.
            let mut errs = Vec::new();
            let mut list = Vec::new();
            for id in only {
                match self.seeds.iter().find(|s| s.id() == id) {
                    None => errs.push(format!("[s{id}] no está en la lista de seeds de la app")),
                    Some(s) if s.only_dev() && !dev => errs.push(format!(
                        "[s{id}] es solo de desarrollo (is_only_dev) y app.debug es false"
                    )),
                    Some(s) => list.push(s.as_ref()),
                }
            }
            if !errs.is_empty() {
                return Err(bad(format!("no se corrió ningún seed:\n  - {}", errs.join("\n  - "))));
            }
            list
        } else {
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
        };
        if targets.is_empty() {
            println!("Nada que sembrar.");
            return Ok(0);
        }

        let mut ran = 0;
        for s in &targets {
            if s.only_dev() && !dev {
                println!("Omitido:     s{} (solo dev)", s.id());
                continue;
            }
            let start = Instant::now();
            println!("Sembrando:   s{}", s.id());
            if let Err(e) = s.run_seed().await {
                return Err(self.seed_failed(s.id(), e).await);
            }
            self.save_seed(s.id(), SeedResult::Ok, None).await?;
            println!("Sembrado:    s{} ({} ms)", s.id(), start.elapsed().as_millis());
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
            "[s{id}] {}\n  ⚠ el seed puede haber quedado a medias: revísalo a mano",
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
        self.migrate_records_index().await?;
        let indexes = [
            IndexModel::builder().keys(doc! { "migration_id": 1, "seq": 1 }).build(),
            IndexModel::builder().keys(doc! { "seq": 1 }).build(),
        ];
        self.records_coll().create_indexes(indexes).await.map_err(|e| {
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

    /// Historial completo en orden de ejecución. Los registros anteriores al
    /// campo `seq` (seq 0) quedan primero, en orden de `_id`.
    async fn records(&self) -> Result<Vec<MigrationRecord>, ForgeError> {
        self.records_coll()
            .find(doc! {})
            .sort(doc! { "seq": 1, "_id": 1 })
            .await
            .map_err(|e| db_err("migration::records", "No se pudieron leer las migraciones", e))?
            .try_collect()
            .await
            .map_err(|e| db_err("migration::records", "No se pudieron leer las migraciones", e))
    }

    /// Antes `migrations` tenía un índice único en `migration_id` (un registro
    /// por migración). Ahora es un historial: si existe ese índice, se borra.
    async fn migrate_records_index(&self) -> Result<(), ForgeError> {
        let cursor = match self.records_coll().list_indexes().await {
            Ok(cursor) => cursor,
            // La colección todavía no existe: no hay índice viejo.
            Err(e) if matches!(&*e.kind, ErrorKind::Command(c) if c.code == 26) => return Ok(()),
            Err(e) => {
                return Err(db_err(
                    "migration::ensure_system",
                    "No se pudieron leer los índices de migraciones",
                    e,
                ));
            }
        };
        let indexes: Vec<IndexModel> = cursor.try_collect().await.map_err(|e| {
            db_err(
                "migration::ensure_system",
                "No se pudieron leer los índices de migraciones",
                e,
            )
        })?;
        let legacy = indexes
            .iter()
            .find(|i| i.keys == doc! { "migration_id": 1 } && i.options.as_ref().and_then(|o| o.unique) == Some(true));
        if let Some(name) = legacy.and_then(|i| i.options.as_ref()).and_then(|o| o.name.clone()) {
            self.records_coll().drop_index(name).await.map_err(|e| {
                db_err(
                    "migration::ensure_system",
                    "No se pudo quitar el índice único de migration_id",
                    e,
                )
            })?;
        }
        Ok(())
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
    e.message = format!("[m{id}] {}", e.message);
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
