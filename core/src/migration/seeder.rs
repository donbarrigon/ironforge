//! Trait `Seeder` (lo implementa cada seed de la app) y `DynSeeder` (versión
//! con futures en `Box` para guardarlos en un `Vec`).

use std::future::Future;

use super::migration::BoxFuture;
use crate::ForgeError;

/// Un seed: datos iniciales que corren una sola vez.
///
/// ```ignore
/// pub struct UsersAdmin;
///
/// impl Seeder for UsersAdmin {
///     fn seed_id(&self) -> &'static str { "261122_1501_users_admin" }
///
///     async fn run(&self) -> Result<(), ForgeError> {
///         User { name: "admin".into(), ..Default::default() }.create().await?;
///         Ok(())
///     }
/// }
/// ```
///
/// - Corren en orden de `seed_id`, después de las migraciones (`migrate --seed`)
///   o solos (`migrate seed`).
/// - Si termina bien queda `ok` en `migration_seeds` y no vuelve a correr.
/// - Si falla queda `error` con el mensaje y se vuelve a correr la próxima vez.
///   No hay transacción: lo que alcanzó a hacer queda hecho.
pub trait Seeder: Send + Sync + 'static {
    /// `yymmdd_hhNN_nombre`, lo escribe blacksmith. Ej: `"261122_1501_users_admin"`.
    fn seed_id(&self) -> &'static str;

    /// `true` = solo corre en desarrollo (`app.debug: true`).
    fn is_only_dev(&self) -> bool {
        false
    }

    fn run(&self) -> impl Future<Output = Result<(), ForgeError>> + Send;
}

/// Versión object-safe de [`Seeder`]. Se implementa sola para todo
/// `T: Seeder`; la lista de la app es `Vec<Box<dyn DynSeeder>>`.
pub trait DynSeeder: Send + Sync {
    fn id(&self) -> &'static str;
    fn only_dev(&self) -> bool;
    fn run_seed(&self) -> BoxFuture<'_, Result<(), ForgeError>>;
}

impl<T: Seeder> DynSeeder for T {
    fn id(&self) -> &'static str {
        self.seed_id()
    }

    fn only_dev(&self) -> bool {
        self.is_only_dev()
    }

    fn run_seed(&self) -> BoxFuture<'_, Result<(), ForgeError>> {
        Box::pin(self.run())
    }
}
