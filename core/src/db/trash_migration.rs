//! Migración de la colección `trash`. La migración de la app solo llama
//! estas funciones:
//!
//! ```ignore
//! fn coll_name(&self) -> &'static str { ironforge::db::trash_model::TRASH_COLL }
//! async fn up(&self) -> Result<Schema, ForgeError> { trash_migration_up() }
//! async fn down(&self) -> Result<Schema, ForgeError> { trash_migration_down() }
//! ```

use crate::{
    ForgeError,
    migration::{Schema, UniqueType, Validation},
};

pub fn trash_migration_up() -> Result<Schema, ForgeError> {
    Ok(Schema::create_collection(|col| {
        col.id();
        col.string("collection").len(120);
        col.foreign_id("collection_id");
        col.json("data");
        col.date_time("deleted_at").index().desc();

        col.unique("collection,collection_id", UniqueType::Normal);
    })
    .validation(Validation::Auto))
}

pub fn trash_migration_down() -> Result<Schema, ForgeError> {
    Ok(Schema::drop_collection())
}
