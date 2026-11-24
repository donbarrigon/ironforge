//! Migraciones de MongoDB estilo Laravel. Diseño en `.claude/rules/migraciones.md`.
//!
//! - [`Migration`]: lo implementa cada migración de la app (`up`/`down` devuelven un [`Schema`]).
//! - [`Schema`]: `create_collection`, `alter_collection`, `rename_collection`,
//!   `drop_collection`, `revert`, `none`.
//! - [`Blueprint`]: campos e índices (`col.string("email").unique(UniqueType::Normal)`).
//! - [`Seeder`]: datos iniciales que corren una sola vez (`seed_id` + `run`).
//! - [`run`]: entrada del binario `src/bin/migrate` de la app.

mod blueprint;
mod cli;
mod field;
mod index;
mod migration;
mod models;
mod plan;
mod resolve;
mod runner;
mod schema;
mod seeder;
mod validation;

pub use blueprint::{Blueprint, DropField, RenameField};
pub use cli::run;
pub use field::{Field, FieldDef, FieldKind, Hashable, Item, Textual, kind};
pub use index::{IndexBuilder, IndexDef, SpecialIndexBuilder, UniqueType};
pub use migration::{BoxFuture, DynMigration, Migration};
pub use models::{MigrationOp, MigrationRecord, SchemaOpKind, SchemaVersion, SeedRecord, SeedResult};
pub use plan::Step;
pub use runner::{MigrationStatus, Migrator, SeederStatus};
pub use schema::Schema;
pub use seeder::{DynSeeder, Seeder};
pub use validation::{Validation, ValidationMode, ValidationState};

pub use mongodb::options::{IndexOptions, ValidationAction, ValidationLevel};
