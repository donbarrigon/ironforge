//! Historial de cambios: quién hizo qué acción sobre qué documento.
//!
//! ```ignore
//! History::record::<SessionUser>(c, service.clone(), Some(old), ActionType::Update, Some("Service update")).await;
//! History::record_with_user(user_id, user, None, ActionType::Create, Some("User register")).await;
//! ```
//!
//! Registrar nunca falla hacia afuera: si algo sale mal se escribe en el log
//! y la petición sigue.

use mongodb::bson::{DateTime, oid::ObjectId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Authenticatable, Context, ODModel, log};

/// Nombre de la colección del historial.
pub const HISTORY_COLL: &str = "history";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionType {
    Find,
    Create,
    Update,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct History {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    pub action: ActionType,
    /// Quién hizo el cambio.
    pub user_id: ObjectId,
    /// Colección afectada, ej. "users".
    pub entity: String,
    /// Documento afectado.
    pub entity_id: ObjectId,
    /// Datos anteriores que cambiaron.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Descripción del cambio.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created_at: DateTime,
}

impl ODModel for History {
    fn coll_name() -> &'static str {
        HISTORY_COLL
    }

    fn get_id(&self) -> Option<ObjectId> {
        self.id
    }

    fn set_id(&mut self, id: ObjectId) {
        self.id = Some(id);
    }
}

impl History {
    /// Registra el cambio con el usuario de la sesión actual. `A` es el tipo
    /// autenticable de la app (el mismo de `c.auth::<A>()`).
    pub async fn record<A: Authenticatable>(
        c: &mut Context,
        model: impl ODModel,
        data: Option<Value>,
        action: ActionType,
        description: Option<impl Into<String>>,
    ) {
        let auth = match c.auth::<A>().await {
            Ok(auth) => auth,
            Err(e) => {
                log::error(
                    "Failed to record history: no session",
                    Some(json!({ "mod": "history::record", "error": e.to_string(), "data": data })),
                );
                return;
            }
        };
        Self::record_with_user(auth.user_id, model, data, action, description).await;
    }

    /// Registra el cambio con un usuario explícito (ej. flujos sin sesión,
    /// como verificar el email con un token).
    pub async fn record_with_user<T: ODModel>(
        user_id: ObjectId,
        model: T,
        data: Option<Value>,
        action: ActionType,
        description: Option<impl Into<String>>,
    ) {
        let Some(entity_id) = model.get_id() else {
            log::error(
                "Failed to record history: model without id",
                Some(json!({ "mod": "history::record_with_user", "error": "model without id", "data": data })),
            );
            return;
        };

        let mut history = Self {
            id: None,
            action,
            user_id,
            entity: T::coll_name().to_string(),
            entity_id,
            data,
            description: description.map(Into::into),
            created_at: DateTime::now(),
        };
        if let Err(e) = history.create().await {
            log::error(
                "Failed to record history",
                Some(json!({ "mod": "history::record_with_user", "error": e.to_string(), "data": history })),
            );
        }
    }
}
