---
paths:
  - "macros/**"
---
# Macros procedurales (`macros/`, crate `ironforge-macros`)

- `#[controller]` / `#[middleware]` (`controller.rs`): la fn debe ser `pub`, **sin** `async` y **sin** tipo de retorno. La macro agrega `async` y `-> Result<(), ForgeError>`. Los errores de uso se emiten con `syn::Error::new_spanned` y mensajes en inglés.
- `router_build!` (`router_builder.rs`): DSL de rutas sobre `RouterBuilder` (métodos HTTP, prefijos, grupos, middlewares).
- `rules!` (`rules.rs`): DSL de validación que genera el cuerpo de `Validator::validate`. Soporta negación, argumentos y mensaje custom `(..)`.
- Dependencias: syn 2 (`full`), quote, darling, proc-macro2.
- Las macros se re-exportan desde `core/src/lib.rs` (`pub use ironforge_macros::{..}`).
