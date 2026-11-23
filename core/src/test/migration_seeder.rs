//! API pública de seeds tal como la usa una app: `impl Seeder` con `async fn`
//! y lista de `Box<dyn DynSeeder>`.

use crate::ForgeError;
use crate::migration::{DynSeeder, Seeder};

struct UsersAdmin;

impl Seeder for UsersAdmin {
    fn seed_id(&self) -> &'static str {
        "261122_1501_users_admin"
    }

    async fn run(&self) -> Result<(), ForgeError> {
        Ok(())
    }
}

struct DemoData;

impl Seeder for DemoData {
    fn seed_id(&self) -> &'static str {
        "261122_1502_demo_data"
    }

    fn is_only_dev(&self) -> bool {
        true
    }

    async fn run(&self) -> Result<(), ForgeError> {
        Err(ForgeError::internal().message("falló"))
    }
}

#[tokio::test]
async fn lista_de_seeds() {
    crate::config::init_test_env();
    let list: Vec<Box<dyn DynSeeder>> = vec![Box::new(UsersAdmin), Box::new(DemoData)];
    assert_eq!(list[0].id(), "261122_1501_users_admin");
    assert!(!list[0].only_dev());
    assert!(list[1].only_dev());
    assert!(list[0].run_seed().await.is_ok());
    assert_eq!(list[1].run_seed().await.unwrap_err().message, "falló");
}
