//! Aplica un Blueprint sobre el estado anterior de la colección (vacío en
//! `create_collection`) y valida todo antes de tocar Mongo. Sin I/O.

use super::blueprint::{Blueprint, DropField, DropIndex, RenameField};
use super::field::{FieldDef, FieldKind};
use super::index::{self, IndexDef, IndexKind, IndexSpec, UniqueType};
use super::validation::{as_f64, int_bits, int_limits, string_max_len};

/// Campos e índices de una colección en una versión.
#[derive(Debug, Clone, Default)]
pub(crate) struct State {
    pub fields: Vec<FieldDef>,
    pub indexes: Vec<IndexDef>,
}

#[derive(Debug)]
pub(crate) struct Resolved {
    pub state: State,
    pub renamed: Vec<RenameField>,
    pub dropped: Vec<DropField>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Create,
    Alter,
}

pub(crate) fn resolve(base: &State, bp: Blueprint, mode: Mode) -> Result<Resolved, Vec<String>> {
    let Blueprint {
        fields: new_fields,
        indexes: mut specs,
        renames,
        drops,
        drop_indexes,
        errors,
    } = bp;
    let mut errs = errors;
    let mut warns = Vec::new();

    if mode == Mode::Create {
        if !renames.is_empty() || !drops.is_empty() || !drop_indexes.is_empty() {
            errs.push("rename_field, drop_field y drop_index solo se usan en alter_collection".into());
        }
        for f in new_fields.iter().filter(|f| f.change) {
            errs.push(format!("campo [{}]: change() solo se usa en alter_collection", f.name));
        }
    }

    let mut fields = base.fields.clone();
    let mut indexes = base.indexes.clone();

    // 1. Índices eliminados
    for drop in drop_indexes {
        let pos = match &drop {
            DropIndex::Name(name) => indexes.iter().position(|i| &i.name == name),
            DropIndex::On(on) => index::find_on(&indexes, on),
        };
        match pos {
            Some(p) => {
                indexes.remove(p);
            }
            None => {
                let label = match drop {
                    DropIndex::Name(n) => n,
                    DropIndex::On(f) => f,
                };
                errs.push(format!("drop_index: no existe el índice [{label}]"));
            }
        }
    }

    // 2. Campos renombrados
    for r in &renames {
        if let Some(idx) = indexes.iter().find(|i| i.uses(&r.from)) {
            errs.push(format!(
                "rename_field [{}]: lo usa el índice [{}], elimínalo antes con drop_index",
                r.from, idx.name
            ));
            continue;
        }
        let (from_parent, from_leaf) = split_path(&r.from);
        let (to_parent, to_leaf) = split_path(&r.to);
        if to_parent.is_some() && to_parent != from_parent {
            errs.push(format!(
                "rename_field [{} → {}]: solo se renombra dentro del mismo objeto",
                r.from, r.to
            ));
            continue;
        }
        match siblings_mut(&mut fields, from_parent) {
            Some(list) => {
                if list.iter().any(|f| f.name == to_leaf) {
                    errs.push(format!("rename_field: ya existe el campo [{}]", r.to));
                } else if let Some(f) = list.iter_mut().find(|f| f.name == from_leaf) {
                    f.name = to_leaf.to_string();
                } else {
                    errs.push(format!("rename_field: no existe el campo [{}]", r.from));
                }
            }
            None => errs.push(format!("rename_field: no existe el campo [{}]", r.from)),
        }
    }

    // 3. Campos eliminados
    for d in &drops {
        if let Some(idx) = indexes.iter().find(|i| i.uses(&d.name)) {
            errs.push(format!(
                "drop_field [{}]: lo usa el índice [{}], elimínalo antes con drop_index",
                d.name, idx.name
            ));
            continue;
        }
        let (parent, leaf) = split_path(&d.name);
        let removed = siblings_mut(&mut fields, parent)
            .and_then(|list| list.iter().position(|f| f.name == leaf).map(|p| list.remove(p)));
        if removed.is_none() {
            errs.push(format!("drop_field: no existe el campo [{}]", d.name));
        }
    }

    // 4. Campos nuevos o modificados
    let mut seen = Vec::new();
    for f in new_fields {
        if seen.contains(&f.name) {
            errs.push(format!("campo [{}] declarado dos veces", f.name));
            continue;
        }
        seen.push(f.name.clone());
        validate_field(&f, &f.name, &mut errs);
        collect_field_specs(&f, "", &mut specs);

        let pos = fields.iter().position(|e| e.name == f.name);
        match (pos, f.change) {
            (Some(p), true) => fields[p] = f,
            (None, true) => errs.push(format!("campo [{}]: change() sobre un campo que no existe", f.name)),
            (Some(_), false) => errs.push(format!("campo [{}]: ya existe, usa .change() para modificarlo", f.name)),
            (None, false) => fields.push(f),
        }
    }

    // 5. Índices nuevos
    for spec in &specs {
        check_index_types(spec, &fields, &mut errs, &mut warns);
        match index::resolve(spec) {
            Ok(def) => {
                if indexes.iter().any(|i| i.name == def.name) {
                    errs.push(format!("índice [{}]: ya existe", def.name));
                } else {
                    indexes.push(def);
                }
            }
            Err(e) => errs.push(e),
        }
    }
    if indexes.iter().filter(|i| i.is_text()).count() > 1 {
        errs.push("Mongo permite un solo índice full_text por colección".into());
    }

    if !errs.is_empty() {
        return Err(errs);
    }
    Ok(Resolved {
        state: State { fields, indexes },
        renamed: renames,
        dropped: drops,
        warnings: warns,
    })
}

// ─── Validaciones ───────────────────────────────────────────────────────────

fn validate_field(f: &FieldDef, path: &str, errs: &mut Vec<String>) {
    let name_ok = !f.name.is_empty() && !f.name.starts_with('$') && !f.name.contains('.') && !f.name.contains(',');
    if !name_ok {
        errs.push(format!("campo [{path}]: nombre inválido"));
    }
    errs.extend(f.errors.iter().cloned());

    let min = f.min.as_ref().and_then(as_f64);
    let max = f.max.as_ref().and_then(as_f64);
    if let (Some(lo), Some(hi)) = (min, max) {
        if lo > hi {
            errs.push(format!("campo [{path}]: min ({lo}) es mayor que max ({hi})"));
        }
    }

    match f.kind {
        FieldKind::Int => {
            let bits = int_bits(f);
            if ![8, 16, 32, 64].contains(&bits) {
                errs.push(format!(
                    "campo [{path}]: int().len({bits}) inválido, usa 8, 16, 32 o 64"
                ));
            } else {
                let (lo, hi) = int_limits(bits, f.unsigned);
                let label = format!("{}{bits}", if f.unsigned { "u" } else { "i" });
                if let Some(m) = min.filter(|m| (*m as i128) < lo) {
                    errs.push(format!("campo [{path}]: min ({m}) no cabe en {label}"));
                }
                if let Some(m) = max.filter(|m| (*m as i128) > hi) {
                    errs.push(format!("campo [{path}]: max ({m}) no cabe en {label}"));
                }
            }
        }
        FieldKind::String | FieldKind::Char => {
            if f.len == Some(0) {
                errs.push(format!("campo [{path}]: len debe ser mayor que 0"));
            }
            if let (Some(lo), Some(hi)) = (min, string_max_len(f)) {
                if lo as i64 > hi {
                    errs.push(format!(
                        "campo [{path}]: min ({lo}) es mayor que la longitud máxima ({hi})"
                    ));
                }
            }
        }
        FieldKind::Double | FieldKind::Decimal => {
            if f.unsigned && min.is_some_and(|m| m < 0.0) {
                errs.push(format!("campo [{path}]: unsigned con min negativo"));
            }
            if f.kind == FieldKind::Decimal {
                if let Some(p) = f.len {
                    if !(1..=34).contains(&p) {
                        errs.push(format!("campo [{path}]: precisión de decimal entre 1 y 34"));
                    }
                    if f.scale.is_some_and(|s| s > p) {
                        errs.push(format!("campo [{path}]: la escala no puede ser mayor que la precisión"));
                    }
                }
            }
        }
        FieldKind::Enum => {
            if f.one_of.as_ref().is_none_or(|v| v.is_empty()) {
                errs.push(format!("campo [{path}]: enum_ sin valores"));
            }
        }
        FieldKind::Object => {
            let mut seen = Vec::new();
            for sub in &f.fields {
                if seen.contains(&&sub.name) {
                    errs.push(format!("campo [{path}.{}] declarado dos veces", sub.name));
                }
                seen.push(&sub.name);
                validate_field(sub, &format!("{path}.{}", sub.name), errs);
            }
        }
        FieldKind::Array => {
            if let Some(items) = &f.items {
                // Los subcampos de un array de objetos se indexan como `array.campo`.
                if items.kind == FieldKind::Object {
                    for sub in &items.fields {
                        validate_field(sub, &format!("{path}.{}", sub.name), errs);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Valida que el tipo del campo admita el índice, y avisa de `unique Normal` sobre `optional`.
fn check_index_types(spec: &IndexSpec, fields: &[FieldDef], errs: &mut Vec<String>, warns: &mut Vec<String>) {
    for path in spec.paths() {
        if spec.kind == IndexKind::Wildcard {
            continue;
        }
        let Some(f) = find_field(fields, &path) else {
            warns.push(format!(
                "índice sobre [{path}]: el campo no está declarado en el esquema"
            ));
            continue;
        };
        let ok = match spec.kind {
            IndexKind::Text => {
                matches!(
                    f.kind,
                    FieldKind::String | FieldKind::Char | FieldKind::Text | FieldKind::Enum
                ) || (f.kind == FieldKind::Array && f.items.as_ref().is_some_and(|i| i.kind == FieldKind::Text))
            }
            IndexKind::Geo => f.kind == FieldKind::Point,
            IndexKind::Ttl => matches!(f.kind, FieldKind::Date | FieldKind::DateTime),
            IndexKind::Hashed => !matches!(f.kind, FieldKind::Array),
            IndexKind::Asc | IndexKind::Wildcard => true,
        };
        if !ok {
            let label = match spec.kind {
                IndexKind::Text => "full_text requiere un campo de texto",
                IndexKind::Geo => "geo requiere un campo point",
                IndexKind::Ttl => "ttl requiere un campo de fecha",
                IndexKind::Hashed => "hashed no admite arrays",
                _ => "tipo no admitido",
            };
            errs.push(format!("índice sobre [{path}]: {label}"));
        }
        if spec.unique == Some(UniqueType::Normal) && f.optional {
            warns.push(format!(
                "unique(Normal) sobre [{path}] que es optional: dos documentos sin el campo chocan, considera UniqueType::Sparse"
            ));
        }
    }
}

// ─── Rutas ──────────────────────────────────────────────────────────────────

/// Índices declarados en los campos (incluye subcampos), con su ruta completa.
fn collect_field_specs(f: &FieldDef, prefix: &str, out: &mut Vec<IndexSpec>) {
    let path = if prefix.is_empty() {
        f.name.clone()
    } else {
        format!("{prefix}.{}", f.name)
    };
    if let Some(index) = &f.index {
        out.push(index.to_spec(&path));
    }
    for sub in &f.fields {
        collect_field_specs(sub, &path, out);
    }
    if let Some(items) = &f.items {
        for sub in &items.fields {
            collect_field_specs(sub, &path, out);
        }
    }
}

/// `"a.b.c"` → (`Some("a.b")`, `"c"`).
fn split_path(path: &str) -> (Option<&str>, &str) {
    match path.rsplit_once('.') {
        Some((parent, leaf)) => (Some(parent), leaf),
        None => (None, path),
    }
}

fn children(f: &FieldDef) -> Option<&Vec<FieldDef>> {
    match f.kind {
        FieldKind::Object => Some(&f.fields),
        FieldKind::Array => f
            .items
            .as_ref()
            .filter(|i| i.kind == FieldKind::Object)
            .map(|i| &i.fields),
        _ => None,
    }
}

fn children_mut(f: &mut FieldDef) -> Option<&mut Vec<FieldDef>> {
    match f.kind {
        FieldKind::Object => Some(&mut f.fields),
        FieldKind::Array => f
            .items
            .as_mut()
            .filter(|i| i.kind == FieldKind::Object)
            .map(|i| &mut i.fields),
        _ => None,
    }
}

pub(crate) fn find_field<'a>(fields: &'a [FieldDef], path: &str) -> Option<&'a FieldDef> {
    let mut list = fields;
    let mut segments = path.split('.').peekable();
    while let Some(seg) = segments.next() {
        let f = list.iter().find(|f| f.name == seg)?;
        if segments.peek().is_none() {
            return Some(f);
        }
        list = children(f)?;
    }
    None
}

/// Lista de campos que contiene `parent` (la raíz si es `None`).
fn siblings_mut<'a>(fields: &'a mut Vec<FieldDef>, parent: Option<&str>) -> Option<&'a mut Vec<FieldDef>> {
    let Some(parent) = parent else {
        return Some(fields);
    };
    let mut list = fields;
    for seg in parent.split('.') {
        let f = list.iter_mut().find(|f| f.name == seg)?;
        list = children_mut(f)?;
    }
    Some(list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migration::field::Item;

    fn create(f: impl FnOnce(&mut Blueprint)) -> Result<Resolved, Vec<String>> {
        resolve(&State::default(), Blueprint::build(f), Mode::Create)
    }

    #[test]
    fn create_basico() {
        let r = create(|col| {
            col.id();
            col.string("email").unique(UniqueType::Normal);
            col.string("phone").optional().unique(UniqueType::Normal);
            col.date_time("created_at").index().desc();
            col.object("profile", |p| {
                p.string("city").index();
            });
            col.index("email,-created_at");
            col.morphs("owner");
        })
        .unwrap();
        let names: Vec<_> = r.state.indexes.iter().map(|i| i.name.as_str()).collect();
        assert!(names.contains(&"email_1"));
        assert!(names.contains(&"created_at_-1"));
        assert!(names.contains(&"profile.city_1"));
        assert!(names.contains(&"email_1_created_at_-1"));
        assert!(names.contains(&"owner_type_1_owner_id_1"));
        assert_eq!(r.warnings.len(), 1, "unique Normal sobre optional avisa");
    }

    #[test]
    fn create_errores() {
        let errs = create(|col| {
            col.int("a").len(7);
            col.int("b").len(8).max(500);
            col.string("c").len(10).min(20);
            col.string("d").desc();
            col.string("e");
            col.string("e");
            col.full_text("e");
            col.full_text("d");
            col.ttl("e", 60);
            col.array("tags", Item::Int);
            col.hashed("tags");
            col.drop_field("x", false);
        })
        .unwrap_err();
        let all = errs.join("\n");
        assert!(all.contains("len(7)"), "{all}");
        assert!(all.contains("no cabe en i8"), "{all}");
        assert!(all.contains("longitud máxima"), "{all}");
        assert!(all.contains("desc() requiere"), "{all}");
        assert!(all.contains("declarado dos veces"), "{all}");
        assert!(all.contains("un solo índice full_text"), "{all}");
        assert!(all.contains("ttl requiere"), "{all}");
        assert!(all.contains("hashed no admite arrays"), "{all}");
        assert!(all.contains("solo se usan en alter_collection"), "{all}");
    }

    #[test]
    fn alter_sobre_base() {
        let base = create(|col| {
            col.id();
            col.string("name").index();
            col.string("phone");
            col.int("age");
            col.index("phone");
        })
        .unwrap()
        .state;

        let r = resolve(
            &base,
            Blueprint::build(|col| {
                col.string("avatar").optional();
                col.string("name").len(150).change();
                col.drop_index_on("phone");
                col.rename_field("phone", "mobile");
                col.drop_field("age", true);
                col.index("mobile");
            }),
            Mode::Alter,
        )
        .unwrap();
        let names: Vec<_> = r.state.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["_id", "name", "mobile", "avatar"]);
        assert_eq!(r.state.fields[1].len, Some(150));
        let idx: Vec<_> = r.state.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(idx, ["name_1", "mobile_1"]);
        assert_eq!(r.renamed.len(), 1);
        assert_eq!(r.dropped.len(), 1);

        // Renombrar un campo indexado sin quitar el índice es error.
        let errs = resolve(
            &base,
            Blueprint::build(|col| {
                col.rename_field("name", "full_name");
                col.string("phone");
            }),
            Mode::Alter,
        )
        .unwrap_err();
        let all = errs.join("\n");
        assert!(all.contains("lo usa el índice [name_1]"), "{all}");
        assert!(all.contains("usa .change()"), "{all}");
    }
}
