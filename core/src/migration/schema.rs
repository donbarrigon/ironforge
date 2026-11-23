//! `Schema`: lo que devuelven `up` y `down`. Solo describe la operación; el
//! runner la ejecuta después del código de `up`/`down` y antes de `after_up`/`after_down`.

use mongodb::options::{ValidationAction, ValidationLevel};

use super::blueprint::Blueprint;
use super::validation::{Validation, ValidationCfg};

#[derive(Debug)]
pub(crate) enum SchemaOp {
    None,
    Create(Blueprint),
    Alter(Blueprint),
    Rename { from: String, to: String },
    Drop,
    Revert,
}

/// Operación de esquema sobre la colección de `coll_name()`.
#[derive(Debug)]
#[must_use = "devuelve el Schema desde up/down: Ok(Schema::...)"]
pub struct Schema {
    pub(crate) op: SchemaOp,
    pub(crate) cfg: ValidationCfg,
    pub(crate) errors: Vec<String>,
}

impl Schema {
    fn new(op: SchemaOp) -> Self {
        Self {
            op,
            cfg: ValidationCfg::default(),
            errors: Vec::new(),
        }
    }

    /// Crea la colección. Falla si ya existe (con o sin datos).
    pub fn create_collection(f: impl FnOnce(&mut Blueprint)) -> Self {
        Self::new(SchemaOp::Create(Blueprint::build(f)))
    }

    /// Modifica la colección a partir de su última versión en `migration_schemas`:
    /// solo se escriben los cambios. En el `down` se revierte con `Schema::revert()`.
    pub fn alter_collection(f: impl FnOnce(&mut Blueprint)) -> Self {
        Self::new(SchemaOp::Alter(Blueprint::build(f)))
    }

    /// Renombra la colección (conserva índices y validador) y mueve su historial.
    /// En `up`, `coll_name()` debe ser el nombre nuevo.
    pub fn rename_collection(from: impl Into<String>, to: impl Into<String>) -> Self {
        Self::new(SchemaOp::Rename {
            from: from.into(),
            to: to.into(),
        })
    }

    /// Borra la colección. Los datos se pierden.
    pub fn drop_collection() -> Self {
        Self::new(SchemaOp::Drop)
    }

    /// Solo en `down` de un `alter_collection`: vuelve a la versión anterior del
    /// esquema (índices, validador y `rename_field` con datos). Los datos
    /// borrados con `drop_field(.., true)` no se recuperan.
    pub fn revert() -> Self {
        Self::new(SchemaOp::Revert)
    }

    /// Migración solo de datos.
    pub fn none() -> Self {
        Self::new(SchemaOp::None)
    }

    // === Validación (create / alter) ============================

    fn cfg(mut self, method: &str, f: impl FnOnce(&mut ValidationCfg)) -> Self {
        if matches!(self.op, SchemaOp::Create(_) | SchemaOp::Alter(_)) {
            f(&mut self.cfg);
        } else {
            self.errors.push(format!(
                "{method}() solo se usa con create_collection o alter_collection"
            ));
        }
        self
    }

    pub fn validation(self, validation: Validation) -> Self {
        self.cfg("validation", |c| c.validation = Some(validation))
    }

    pub fn validation_level(self, level: ValidationLevel) -> Self {
        self.cfg("validation_level", |c| c.level = Some(level))
    }

    pub fn validation_action(self, action: ValidationAction) -> Self {
        self.cfg("validation_action", |c| c.action = Some(action))
    }

    /// `false` = rechaza campos no declarados (solo con `Validation::Auto`/`Add`).
    pub fn additional_properties(self, allow: bool) -> Self {
        self.cfg("additional_properties", |c| c.additional_properties = Some(allow))
    }
}
