//! API pública de migraciones tal como la usa una app: `impl Migration` con
//! `async fn`, lista de `Box<dyn DynMigration>` y los builders del Blueprint.

use crate::ForgeError;
use crate::migration::{DynMigration, IndexOptions, Item, Migration, Schema, UniqueType, Validation, ValidationLevel};
use mongodb::bson::doc;

struct CreateUsers;

impl Migration for CreateUsers {
    fn migration_id(&self) -> &'static str {
        "261122_1401_create_users"
    }

    fn coll_name(&self) -> &'static str {
        "users"
    }

    async fn up(&self) -> Result<Schema, ForgeError> {
        Ok(Schema::create_collection(|col| {
            col.id();
            col.string("name").len(120).min(2).index();
            col.string("email").unique(UniqueType::Normal);
            col.string("phone").len(20).optional().unique(UniqueType::Sparse);
            col.enum_("type_document", &["CC", "CE", "NIT"]);
            col.string("document").len(20);
            col.int("age").len(8).unsigned().optional();
            col.decimal("balance").len(12, 2);
            col.boolean("active");
            col.foreign_id("company_id").index();
            col.array("roles", Item::String).min(1).unique_items();
            col.object("profile", |p| {
                p.string("city").optional();
                p.date("birthday").nullable().optional();
            });
            col.date_time("created_at").index().desc();
            col.date_time("expires_at").optional().ttl(3600);
            col.text("bio").optional().full_text();
            col.point("location").optional().geo();
            col.timestamp("updated_at").nullable();
            col.soft_deletes();
            col.morphs("owner");

            col.unique("type_document,document", UniqueType::Normal);
            col.index("active,-created_at").name("active_recent");
            col.hashed("company_id");
            col.wildcard("profile.$**").options(IndexOptions::builder().build());
        })
        .validation(Validation::Add(doc! { "properties": { "email": { "pattern": "@" } } }))
        .validation_level(ValidationLevel::Strict))
    }

    async fn down(&self) -> Result<Schema, ForgeError> {
        Ok(Schema::drop_collection())
    }
}

struct AlterUsers;

impl Migration for AlterUsers {
    fn migration_id(&self) -> &'static str {
        "261128_0901_alter_users_add_avatar"
    }

    fn coll_name(&self) -> &'static str {
        "users"
    }

    async fn up(&self) -> Result<Schema, ForgeError> {
        Ok(Schema::alter_collection(|col| {
            col.string("avatar").optional();
            col.string("name").len(150).change();
            col.drop_index_on("active,-created_at");
            col.rename_field("phone", "mobile");
            col.drop_field("age", true);
        })
        .validation(Validation::Preserve))
    }

    async fn down(&self) -> Result<Schema, ForgeError> {
        Ok(Schema::revert())
    }

    async fn after_up(&self) -> Result<(), ForgeError> {
        Ok(())
    }
}

#[test]
fn lista_de_migraciones() {
    let list: Vec<Box<dyn DynMigration>> = vec![Box::new(CreateUsers), Box::new(AlterUsers)];
    assert_eq!(list[0].id(), "261122_1401_create_users");
    assert_eq!(list[1].collection(), "users");
}

#[tokio::test]
async fn up_y_down_devuelven_schema() {
    crate::config::init_test_env();
    let m: Box<dyn DynMigration> = Box::new(CreateUsers);
    let schema = m.run_up().await.unwrap();
    assert!(schema.errors.is_empty(), "{:?}", schema.errors);
    let schema = m.run_down().await.unwrap();
    assert!(schema.errors.is_empty());

    // validation() fuera de create/alter se acumula como error.
    let s = Schema::drop_collection().validation(Validation::Auto);
    assert_eq!(s.errors.len(), 1);
}
