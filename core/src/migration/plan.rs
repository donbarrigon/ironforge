//! Estado de las migraciones a partir del historial (`migrations` es un log
//! append-only de operaciones `up`/`down`) y validación de un plan de pasos
//! antes de tocar Mongo. Sin I/O (testeable).

use std::collections::HashMap;

use super::models::{MigrationOp, MigrationRecord};

/// Un paso de un plan: correr el `up` o el `down` de una migración.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Up(String),
    Down(String),
}

impl Step {
    pub fn id(&self) -> &str {
        match self {
            Step::Up(id) | Step::Down(id) => id,
        }
    }

    /// Como se escribe en la línea de comandos: `m<id>` o `-m<id>`.
    pub fn label(&self) -> String {
        match self {
            Step::Up(id) => format!("m{id}"),
            Step::Down(id) => format!("-m{id}"),
        }
    }
}

/// Migración ejecutada (su última operación es `up`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Applied {
    pub id: String,
    /// Batch de su último `up`.
    pub batch: i64,
}

/// Última operación de cada migración, indexada por `migration_id`.
/// `records` debe venir ordenado por `seq`.
pub(super) fn last_ops(records: &[MigrationRecord]) -> HashMap<&str, &MigrationRecord> {
    let mut last = HashMap::new();
    for r in records {
        last.insert(r.migration_id.as_str(), r);
    }
    last
}

/// Migraciones ejecutadas en el orden en que se aplicaron (por el `seq` de su
/// último `up`). `records` debe venir ordenado por `seq`.
pub(super) fn applied(records: &[MigrationRecord]) -> Vec<Applied> {
    let mut list: Vec<&MigrationRecord> = last_ops(records)
        .into_values()
        .filter(|r| r.op == MigrationOp::Up)
        .collect();
    list.sort_by_key(|r| (r.seq, r.id));
    list.into_iter()
        .map(|r| Applied {
            id: r.migration_id.clone(),
            batch: r.batch,
        })
        .collect()
}

/// `up` de las que están en el código y no están ejecutadas, en orden de id.
pub(super) fn pending_steps<'a>(code: impl Iterator<Item = &'a str>, applied: &[Applied]) -> Vec<Step> {
    code.filter(|id| !applied.iter().any(|a| a.id == *id))
        .map(|id| Step::Up(id.to_string()))
        .collect()
}

/// `down` en orden inverso de aplicación: `None` = el último batch,
/// `Some(n)` = las últimas `n` (`usize::MAX` = todas).
pub(super) fn rollback_steps(applied: &[Applied], steps: Option<usize>) -> Vec<Step> {
    let rev = applied.iter().rev();
    match steps {
        Some(n) => rev.take(n).map(|a| Step::Down(a.id.clone())).collect(),
        None => {
            let Some(last) = applied.iter().map(|a| a.batch).max() else {
                return Vec::new();
            };
            rev.filter(|a| a.batch == last)
                .map(|a| Step::Down(a.id.clone()))
                .collect()
        }
    }
}

/// Simula el plan en orden sobre el estado actual y devuelve todos los errores:
/// - `up` exige que la migración esté en el código y pendiente.
/// - `down` exige que esté en el código y ejecutada, y que ninguna migración
///   aplicada después (y todavía ejecutada) toque la misma colección, porque
///   `revert` trabaja sobre la última versión del esquema.
///
/// `coll_of` devuelve la colección de una migración del código (`None` si no está).
pub(super) fn validate<'a>(
    steps: &[Step],
    applied: &[Applied],
    coll_of: impl Fn(&str) -> Option<&'a str>,
) -> Result<(), Vec<String>> {
    let mut order: Vec<&str> = applied.iter().map(|a| a.id.as_str()).collect();
    let mut errs = Vec::new();

    for (i, step) in steps.iter().enumerate() {
        let n = i + 1;
        let label = step.label();
        let id = step.id();
        let Some(coll) = coll_of(id) else {
            errs.push(format!(
                "paso {n} ({label}): no está en la lista de migraciones de la app"
            ));
            continue;
        };
        let pos = order.iter().position(|a| *a == id);
        match (step, pos) {
            (Step::Up(_), Some(_)) => errs.push(format!(
                "paso {n} ({label}): ya está ejecutada; para rehacerla usa [-m{id}, m{id}]"
            )),
            (Step::Up(_), None) => order.push(id),
            (Step::Down(_), None) => errs.push(format!("paso {n} ({label}): no está ejecutada")),
            (Step::Down(_), Some(p)) => {
                let blockers: Vec<String> = order[p + 1..]
                    .iter()
                    .rev()
                    .filter(|other| coll_of(other) == Some(coll))
                    .map(|other| format!("-m{other}"))
                    .collect();
                if !blockers.is_empty() {
                    errs.push(format!(
                        "paso {n} ({label}): [{coll}] tiene migraciones posteriores ejecutadas; bájalas primero: [{}]",
                        blockers.join(", ")
                    ));
                }
                order.remove(p);
            }
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

#[cfg(test)]
mod tests {
    use mongodb::bson::DateTime;

    use super::*;

    fn rec(seq: i64, id: &str, op: MigrationOp, batch: i64) -> MigrationRecord {
        MigrationRecord {
            id: None,
            migration_id: id.into(),
            op,
            batch,
            seq,
            ran_at: DateTime::now(),
        }
    }

    fn colls(id: &str) -> Option<&'static str> {
        match id {
            "a" | "c" => Some("users"),
            "b" => Some("posts"),
            "d" => Some("tags"),
            _ => None,
        }
    }

    fn up(id: &str) -> Step {
        Step::Up(id.into())
    }

    fn down(id: &str) -> Step {
        Step::Down(id.into())
    }

    fn ids(list: &[Applied]) -> Vec<&str> {
        list.iter().map(|a| a.id.as_str()).collect()
    }

    #[test]
    fn estado_desde_el_historial() {
        let records = vec![
            rec(1, "a", MigrationOp::Up, 1),
            rec(2, "b", MigrationOp::Up, 1),
            rec(3, "c", MigrationOp::Up, 2),
            rec(4, "b", MigrationOp::Down, 3),
            rec(5, "d", MigrationOp::Up, 4),
            rec(6, "b", MigrationOp::Up, 4),
        ];
        let list = applied(&records);
        assert_eq!(ids(&list), ["a", "c", "d", "b"]);
        assert_eq!(list[3].batch, 4);

        let pending = pending_steps(["a", "b", "c", "d", "e"].into_iter(), &list);
        assert_eq!(pending, [up("e")]);
    }

    #[test]
    fn rollback_ultimo_batch_y_step() {
        let records = vec![
            rec(1, "a", MigrationOp::Up, 1),
            rec(2, "b", MigrationOp::Up, 2),
            rec(3, "c", MigrationOp::Up, 2),
            rec(4, "c", MigrationOp::Down, 3),
        ];
        let list = applied(&records);
        // c ya bajó: el último batch con migraciones ejecutadas es el 2 (solo b)
        assert_eq!(rollback_steps(&list, None), [down("b")]);
        assert_eq!(rollback_steps(&list, Some(1)), [down("b")]);
        assert_eq!(rollback_steps(&list, Some(usize::MAX)), [down("b"), down("a")]);
        assert!(rollback_steps(&[], None).is_empty());
    }

    #[test]
    fn plan_valido_en_orden() {
        let list = applied(&[rec(1, "a", MigrationOp::Up, 1), rec(2, "b", MigrationOp::Up, 1)]);
        // rehacer a: down y up en el mismo plan
        assert_eq!(validate(&[down("a"), up("a")], &list, colls), Ok(()));
        assert_eq!(validate(&[up("c"), down("c"), up("d")], &list, colls), Ok(()));
    }

    #[test]
    fn plan_invalido() {
        let list = applied(&[rec(1, "a", MigrationOp::Up, 1)]);
        let errs = validate(&[up("a"), down("b"), up("x")], &list, colls).unwrap_err();
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs[0].contains("ya está ejecutada"));
        assert!(errs[1].contains("no está ejecutada"));
        assert!(errs[2].contains("no está en la lista"));
    }

    #[test]
    fn down_bloqueado_por_posterior_de_la_misma_coleccion() {
        let list = applied(&[
            rec(1, "a", MigrationOp::Up, 1),
            rec(2, "b", MigrationOp::Up, 1),
            rec(3, "c", MigrationOp::Up, 2),
        ]);
        let errs = validate(&[down("a")], &list, colls).unwrap_err();
        assert!(errs[0].contains("[-mc]"), "{errs:?}");
        // b es de otra colección: no bloquea
        assert_eq!(validate(&[down("b")], &list, colls), Ok(()));
        // bajando primero c, a ya se puede
        assert_eq!(validate(&[down("c"), down("a")], &list, colls), Ok(()));
    }
}
