//! Migración de la colección `history`. La migración de la app solo llama
//! estas funciones:
//!
//! ```ignore
//! fn coll_name(&self) -> &'static str { ironforge::db::history_model::HISTORY_COLL }
//! async fn up(&self) -> Result<Schema, ForgeError> { history_migration_up() }
//! async fn down(&self) -> Result<Schema, ForgeError> { history_migration_down() }
//! ```

use crate::{ForgeError, migration::Schema};

pub fn history_migration_up() -> Result<Schema, ForgeError> {
    Ok(Schema::create_collection(|col| {
        col.id();
        col.enum_("action", &["find", "create", "update", "delete"]);
        col.foreign_id("user_id").index();
        col.string("entity").len(60);
        col.foreign_id("entity_id");
        col.json("data").optional();
        col.text("description").optional();
        col.date_time("created_at");

        col.index("entity,entity_id,-created_at");
    }))
}

pub fn history_migration_down() -> Result<Schema, ForgeError> {
    Ok(Schema::drop_collection())
}
