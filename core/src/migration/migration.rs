//! Trait `Migration` (lo implementa cada migración de la app) y `DynMigration`
//! (versión con futures en `Box` para guardarlas en un `Vec`).

use std::future::Future;
use std::pin::Pin;

use super::schema::Schema;
use crate::ForgeError;

/// Una migración.
///
/// ```ignore
/// pub struct CreateUsers;
///
/// impl Migration for CreateUsers {
///     fn migration_id(&self) -> &'static str { "261122_1401_create_users" }
///     fn coll_name(&self) -> &'static str { "users" }
///
///     async fn up(&self) -> Result<Schema, ForgeError> {
///         Ok(Schema::create_collection(|col| {
///             col.id();
///             col.string("email").unique(UniqueType::Normal);
///         }))
///     }
///
///     async fn down(&self) -> Result<Schema, ForgeError> {
///         Ok(Schema::drop_collection())
///     }
/// }
/// ```
///
/// Orden: código de `up` → se aplica el `Schema` devuelto → `after_up`.
/// Un `Err` detiene la corrida; la migración solo se registra si terminó bien.
pub trait Migration: Send + Sync + 'static {
    /// `yymmdd_hhNN_nombre`, lo escribe blacksmith. Ej: `"261122_1401_create_users"`.
    fn migration_id(&self) -> &'static str;

    /// Colección sobre la que actúa el `Schema`.
    fn coll_name(&self) -> &'static str;

    fn up(&self) -> impl Future<Output = Result<Schema, ForgeError>> + Send;

    fn down(&self) -> impl Future<Output = Result<Schema, ForgeError>> + Send;

    /// Corre después de aplicar el `Schema` de `up` (ej. datos iniciales).
    fn after_up(&self) -> impl Future<Output = Result<(), ForgeError>> + Send {
        async { Ok(()) }
    }

    /// Corre después de aplicar el `Schema` de `down`.
    fn after_down(&self) -> impl Future<Output = Result<(), ForgeError>> + Send {
        async { Ok(()) }
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Versión object-safe de [`Migration`]. Se implementa sola para todo
/// `T: Migration`; la lista de la app es `Vec<Box<dyn DynMigration>>`.
pub trait DynMigration: Send + Sync {
    fn id(&self) -> &'static str;
    fn collection(&self) -> &'static str;
    fn run_up(&self) -> BoxFuture<'_, Result<Schema, ForgeError>>;
    fn run_down(&self) -> BoxFuture<'_, Result<Schema, ForgeError>>;
    fn run_after_up(&self) -> BoxFuture<'_, Result<(), ForgeError>>;
    fn run_after_down(&self) -> BoxFuture<'_, Result<(), ForgeError>>;
}

impl<T: Migration> DynMigration for T {
    fn id(&self) -> &'static str {
        self.migration_id()
    }

    fn collection(&self) -> &'static str {
        self.coll_name()
    }

    fn run_up(&self) -> BoxFuture<'_, Result<Schema, ForgeError>> {
        Box::pin(self.up())
    }

    fn run_down(&self) -> BoxFuture<'_, Result<Schema, ForgeError>> {
        Box::pin(self.down())
    }

    fn run_after_up(&self) -> BoxFuture<'_, Result<(), ForgeError>> {
        Box::pin(self.after_up())
    }

    fn run_after_down(&self) -> BoxFuture<'_, Result<(), ForgeError>> {
        Box::pin(self.after_down())
    }
}
