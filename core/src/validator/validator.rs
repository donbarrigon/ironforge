use crate::{error::validation_error::ValidationError, handler::context::Context};

/// Cualquier struct que `get_body`/`get_body::<Vec<T>>` pueda recibir como
/// destino de deserialización, con validación propia.
///
/// - `prepare_for_validation`: hook para normalizar datos antes de validar
///   (trim, defaults, casing, etc). Tiene implementación por defecto (no-op)
///   -- no todo struct necesita normalizar nada.
/// - `rules`: acá van las reglas de validación reales. La macro `rules!`
///   genera el cuerpo de esta función, y es responsabilidad de ese cuerpo
///   (generado o escrito a mano) llamar `self.prepare_for_validation()`
///   como primer paso. `get_body` solo llama `rules()`, nunca
///   `prepare_for_validation()` directamente.
pub trait Validator {
    fn validate(&mut self, _: &mut Context) -> Result<(), ValidationError> {
        Ok(())
    }

    fn prepare_for_validation(&mut self, _: &mut Context) -> Result<(), ValidationError> {
        Ok(())
    }
}

/// Permite `get_body::<Vec<Item>>()` sin necesitar una función aparte para
/// colecciones: cada elemento corre sus propias reglas (que a su vez llaman
/// su propio `prepare_for_validation`), y acumula los errores en un vector.
impl<T: Validator> Validator for Vec<T> {
    fn validate(&mut self, c: &mut Context) -> Result<(), ValidationError> {
        let mut errors: ValidationError = ValidationError::new();
        for (i, item) in self.iter_mut().enumerate() {
            match item.validate(c) {
                Ok(()) => (),
                Err(ve) => {
                    errors.push_error(i, ve);
                }
            }
        }
        if errors.has_errors() {
            return Err(errors);
        }
        Ok(())
    }
}

/// Un campo opcional se valida solo si viene: `profile => [nested()]` con
/// `profile: Option<ProfileInput>`.
impl<T: Validator> Validator for Option<T> {
    fn validate(&mut self, c: &mut Context) -> Result<(), ValidationError> {
        match self {
            Some(inner) => inner.validate(c),
            None => Ok(()),
        }
    }
}
