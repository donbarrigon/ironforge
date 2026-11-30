---
paths:
  - "core/src/validator/**"
  - "core/src/error/validation_error.rs"
  - "core/src/lang/**"
  - "macros/src/rules.rs"
---
# Validación e i18n

- Trait `Validator`: `validate(&mut self, &mut Context)` y `prepare_for_validation` (no-op por defecto). `get_body::<T>()` llama `validate`. `Vec<T>` acumula los errores de cada elemento con su índice.
- La macro `rules!` genera el cuerpo de `validate`, y ese cuerpo debe llamar primero `prepare_for_validation`.
- `campo => [nested()]` valida un campo que implementa `Validator` (struct, `Vec<T>`, `Option<T>`) y aplana sus errores con `ValidationError::push_nested`: `profile.city`, `items.0.sku`, a cualquier profundidad.
- Las reglas viven en traits por familia: `Required`, `Format`, `Range`, `RangeTime`, `Membership`. Una regla nueva va en el trait que corresponda y en el parser de `macros/src/rules.rs`.
- `ValidationError` / `FieldError` acumulan `(clave_mensaje, placeholders)`. `errors(locale)` lo traduce y lo convierte en `ForgeError` 422.
- i18n (`lang.rs`): `load_translations`, `translate(locale, key)`, `tr(locale, key, params)`. Locale por defecto `env().app.locale`.
