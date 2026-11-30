//! Papelera: el soft delete de ironforge.
//!
//! En vez de marcar `deleted_at` en cada colección, el documento se mueve
//! completo a la colección `trash`, de donde se recupera o se borra del todo.
//!
//! ```ignore
//! Trash::send(appointment).await?;                                      // delete
//! let a: Appointment = Trash::recovery("appointments", id).await?;      // recovery
//! Trash::destroy("appointments", id).await?;                            // destroy
//! let a: Appointment = Trash::take("appointments", id).await?;          // saca sin reinsertar
//! ```

use mongodb::bson::{DateTime, Document, doc, from_document, oid::ObjectId, to_document};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    ForgeError, ODModel,
    db::mongo_odm::{ODMongo, odm},
    log,
};

/// Nombre de la colección de la papelera.
pub const TRASH_COLL: &str = "trash";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trash {
    #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
    pub id: Option<ObjectId>,
    /// Colección de donde salió el documento, ej. "appointments".
    pub collection: String,
    /// `_id` que tenía el documento en su colección.
    pub collection_id: ObjectId,
    /// Documento completo. Es BSON (no JSON) para no perder los tipos
    /// (`ObjectId`, fechas, decimales) al devolverlo a su colección.
    pub data: Document,
    pub deleted_at: DateTime,
}

impl ODModel for Trash {
    fn coll_name() -> &'static str {
        TRASH_COLL
    }

    fn get_id(&self) -> Option<ObjectId> {
        self.id
    }

    fn set_id(&mut self, id: ObjectId) {
        self.id = Some(id);
    }
}

impl Trash {
    /// Mueve el modelo a la papelera: lo guarda en `trash` y lo borra de su
    /// colección (corre los hooks `before_delete`/`after_delete`). Si el
    /// borrado falla, quita la copia de la papelera.
    pub async fn send<T: ODModel>(mut model: T) -> Result<(), ForgeError> {
        let collection_id = model.get_id().ok_or_else(|| {
            let msg = "Document id is None";
            log::error(msg, Some(json!({ "mod": "trash::send", "coll": T::coll_name() })));
            ForgeError::not_found().message(msg)
        })?;
        let data = to_document(&model).map_err(|e| {
            let msg = "Failed to serialize document for trash";
            log::error(msg, Some(json!({ "mod": "trash::send", "error": e.to_string() })));
            ForgeError::internal().message(msg).caused_by(e)
        })?;

        let mut trash = Trash {
            id: None,
            collection: T::coll_name().to_string(),
            collection_id,
            data,
            deleted_at: DateTime::now(),
        };
        trash.create().await?;

        if let Err(e) = model.delete().await {
            if let Err(undo) = trash.delete().await {
                log::error(
                    "Failed to undo trash after delete error",
                    Some(
                        json!({ "mod": "trash::send", "error": undo.to_string(), "trash_id": trash.id.map(|id| id.to_hex()) }),
                    ),
                );
            }
            return Err(e);
        }
        Ok(())
    }

    /// Devuelve el documento a su colección (con su `_id` original), lo quita
    /// de la papelera y lo retorna como `T`.
    pub async fn recovery<T: ODModel>(coll_name: &str, coll_id: ObjectId) -> Result<T, ForgeError> {
        let trash = Self::find_entry(coll_name, coll_id).await?;
        let model = Self::decode::<T>(&trash)?;

        // `create` asigna un id nuevo; acá se inserta el documento tal cual.
        odm()?
            .coll::<Document>(coll_name)
            .insert_one(&trash.data)
            .await
            .map_err(|e| {
                let msg = format!("Failed to restore document [{coll_id}] into {coll_name}");
                log::error(&msg, Some(json!({ "mod": "trash::recovery", "error": e.to_string() })));
                ForgeError::internal().message(msg).caused_by(e)
            })?;

        let mut trash = trash;
        trash.delete().await?;
        Ok(model)
    }

    /// Borra definitivamente el documento de la papelera.
    pub async fn destroy(coll_name: &str, coll_id: ObjectId) -> Result<(), ForgeError> {
        let mut trash = Self::find_entry(coll_name, coll_id).await?;
        trash.delete().await
    }

    /// Saca el documento de la papelera y lo retorna como `T`, **sin**
    /// devolverlo a su colección (recuperar + destruir).
    pub async fn take<T: ODModel>(coll_name: &str, coll_id: ObjectId) -> Result<T, ForgeError> {
        let mut trash = Self::find_entry(coll_name, coll_id).await?;
        let model = Self::decode::<T>(&trash)?;
        trash.delete().await?;
        Ok(model)
    }

    /// Igual que `recovery` con el id en hexadecimal (ej. el `?id=` de la ruta).
    pub async fn recovery_hex<T: ODModel>(coll_name: &str, hex_id: &str) -> Result<T, ForgeError> {
        Self::recovery(coll_name, ODMongo::hex_to_object_id(hex_id)?).await
    }

    /// Igual que `destroy` con el id en hexadecimal.
    pub async fn destroy_hex(coll_name: &str, hex_id: &str) -> Result<(), ForgeError> {
        Self::destroy(coll_name, ODMongo::hex_to_object_id(hex_id)?).await
    }

    async fn find_entry(coll_name: &str, coll_id: ObjectId) -> Result<Trash, ForgeError> {
        let found = Self::coll()?
            .find_one(doc! { "collection": coll_name, "collection_id": coll_id })
            .await
            .map_err(|e| {
                let msg = "Failed to read trash";
                log::error(msg, Some(json!({ "mod": "trash::find_entry", "error": e.to_string() })));
                ForgeError::internal().message(msg).caused_by(e)
            })?;
        found.ok_or_else(|| {
            let msg = format!("Document [{coll_id}] of {coll_name} not found in trash");
            log::warning(&msg, Some(json!({ "mod": "trash::find_entry" })));
            ForgeError::not_found().message(msg)
        })
    }

    fn decode<T: ODModel>(trash: &Trash) -> Result<T, ForgeError> {
        from_document::<T>(trash.data.clone()).map_err(|e| {
            let msg = format!("Trash data of {} does not match the model", trash.collection);
            log::error(&msg, Some(json!({ "mod": "trash::decode", "error": e.to_string() })));
            ForgeError::internal().message(msg).caused_by(e)
        })
    }
}
