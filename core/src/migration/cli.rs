//! Entrada del binario de migraciones de la app (`src/bin/migrate/main.rs`):
//!
//! ```ignore
//! mod migrations;
//! mod seeds;
//!
//! #[tokio::main]
//! async fn main() {
//!     ironforge::migration::run(migrations::migrations(), seeds::seeds()).await;
//! }
//! ```
//!
//! Usa la misma sintaxis que `blacksmith run ...` (blacksmith le pasa los
//! argumentos tal cual): palabras sin `--` y listas entre corchetes.

use std::io::{BufRead, Write};

use serde_json::json;

use super::migration::DynMigration;
use super::models::{MigrationOp, SeedResult};
use super::plan::Step;
use super::runner::Migrator;
use super::seeder::DynSeeder;
use crate::db::mongo_odm::ODMongo;
use crate::{ForgeError, env};

const HELP: &str = "\
Uso: migrate <migration|seed|status|help> ...

Migraciones:
  migration                          Ejecuta las pendientes
  migration rollback [step N]        Revierte el último batch o las últimas N
  migration reset [force]            Revierte todas
  migration refresh [force]          Revierte todas y las vuelve a ejecutar
  migration fresh [force]            Borra todas las colecciones y ejecuta todas
  migration [m<id>, -m<id>, ...]     Solo esas, en ese orden: m<id> = up (pendiente),
                                     -m<id> = down (ejecutada). Todas en un batch nuevo
  migration status [json]            Estado de migraciones y seeds
  migration unlock                   Libera el lock si quedó tomado

  Al final de migration, refresh, fresh o [...]:
  ... seed                           Corre después los seeds pendientes
  ... seed [s<id>, ...]              Corre después solo esos seeds

Seeds:
  seed                               Corre los nuevos y los que fallaron
  seed [s<id>, ...] [force]          Solo esos, en ese orden, aunque ya hayan corrido

  force: no pide confirmación con app.debug false (reset, refresh, fresh, seed [...]).
  Con app.debug false los seeds is_only_dev() no corren.
  En zsh pon la lista entre comillas: '[m261122_1401_create_users]'.";

/// Lee los argumentos, inicializa lo mínimo (env, log, Mongo) y ejecuta el
/// comando. Termina el proceso con código 1 si algo falla.
pub async fn run(migrations: Vec<Box<dyn DynMigration>>, seeds: Vec<Box<dyn DynSeeder>>) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match Command::parse(&args) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("✗ {e}\n\n{HELP}");
            std::process::exit(2);
        }
    };
    if let Command::Help = cmd {
        println!("{HELP}");
        return;
    }

    if let Err(e) = crate::config::load_env() {
        eprintln!("✗ No se pudo cargar env.json: {e}");
        std::process::exit(1);
    }
    crate::log::init();

    if let Err(e) = execute(cmd, migrations, seeds).await {
        eprintln!("✗ {}", e.message);
        std::process::exit(1);
    }
}

async fn execute(
    cmd: Command,
    migrations: Vec<Box<dyn DynMigration>>,
    seeds: Vec<Box<dyn DynSeeder>>,
) -> Result<(), ForgeError> {
    ODMongo::init().await?;
    let migrator = Migrator::new(migrations, seeds).await?;

    match cmd {
        Command::Migrate { seeds } => {
            migrator.migrate(seeds.as_deref()).await?;
        }
        Command::Run { steps, seeds } => {
            migrator.run(&steps, seeds.as_deref()).await?;
        }
        Command::Rollback { step } => {
            migrator.rollback(step).await?;
        }
        Command::Reset { force } => {
            if confirm("Esto revierte TODAS las migraciones.", force) {
                migrator.reset().await?;
            }
        }
        Command::Refresh { force, seeds } => {
            if confirm("Esto revierte y vuelve a ejecutar TODAS las migraciones.", force) {
                migrator.refresh(seeds.as_deref()).await?;
            }
        }
        Command::Fresh { force, seeds } => {
            if confirm("Esto BORRA todas las colecciones de la base.", force) {
                migrator.fresh(seeds.as_deref()).await?;
            }
        }
        Command::Seed { ids, force } => {
            if ids.is_empty() || confirm("Esto vuelve a correr esos seeds aunque ya hayan corrido.", force) {
                migrator.seed(&ids).await?;
            }
        }
        Command::Status { json } => print_status(&migrator, json).await?,
        Command::Unlock => {
            if migrator.unlock().await? {
                println!("Lock liberado.");
            } else {
                println!("No había lock.");
            }
        }
        Command::Help => {}
    }
    Ok(())
}

async fn print_status(migrator: &Migrator, as_json: bool) -> Result<(), ForgeError> {
    let list = migrator.status().await?;
    let seeds = migrator.seed_status().await?;

    if as_json {
        let date = |d: Option<mongodb::bson::DateTime>| d.and_then(|d| d.try_to_rfc3339_string().ok());
        let migrations: Vec<_> = list
            .iter()
            .map(|s| {
                json!({
                    "id": format!("m{}", s.migration_id),
                    "collection": s.collection,
                    "applied": s.is_applied(),
                    "last_op": s.last_op,
                    "batch": s.batch,
                    "ran_at": date(s.ran_at),
                    "in_code": s.in_code,
                })
            })
            .collect();
        let seeds: Vec<_> = seeds
            .iter()
            .map(|s| {
                json!({
                    "id": format!("s{}", s.seed_id),
                    "status": s.status,
                    "error": s.error,
                    "attempts": s.attempts,
                    "only_dev": s.only_dev,
                    "in_code": s.in_code,
                })
            })
            .collect();
        // Una sola línea: blacksmith toma la última línea que empieza con `{`.
        println!("{}", json!({ "migrations": migrations, "seeds": seeds }));
        return Ok(());
    }

    if list.is_empty() {
        println!("No hay migraciones.");
    } else {
        println!("{:<11} {:<6} Migración", "Estado", "Batch");
        for s in &list {
            let state = match (s.last_op, s.in_code) {
                (Some(MigrationOp::Up), true) => "Ejecutada",
                (Some(MigrationOp::Up), false) => "Sin código",
                (Some(MigrationOp::Down), _) => "Revertida",
                (None, _) => "Pendiente",
            };
            let batch = s.batch.map(|b| b.to_string()).unwrap_or_default();
            println!("{state:<11} {batch:<6} m{}", s.migration_id);
        }
    }

    if !seeds.is_empty() {
        println!("\n{:<11} {:<8} Seed", "Estado", "Intentos");
        for s in seeds {
            let state = match (s.status, s.in_code) {
                (_, false) => "Sin código",
                (None, _) => "Pendiente",
                (Some(SeedResult::Ok), _) => "Ejecutado",
                (Some(SeedResult::Error), _) => "Error",
            };
            let dev = if s.only_dev { " (solo dev)" } else { "" };
            println!("{state:<11} {:<8} s{}{dev}", s.attempts, s.seed_id);
            if let (Some(SeedResult::Error), Some(err)) = (s.status, &s.error) {
                println!("{:<20} ↳ {}", "", err.lines().next().unwrap_or_default());
            }
        }
    }
    Ok(())
}

/// Pide confirmación salvo en debug o con `force`.
fn confirm(msg: &str, force: bool) -> bool {
    if force || env().app.debug {
        return true;
    }
    print!("{msg} app.debug es false. ¿Continuar? [s/N]: ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    let ok = matches!(answer.trim().to_lowercase().as_str(), "s" | "si" | "sí" | "y" | "yes");
    if !ok {
        println!("Cancelado.");
    }
    ok
}

// ============================================================
// PARSER
// ============================================================

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    List(Vec<String>),
}

/// Une los argumentos y los parte en palabras y listas `[a, b]`. La shell
/// corta `[a, b]` en varios argumentos; al unirlos se recupera la lista.
/// Dentro de la lista se admiten espacios y saltos de línea alrededor de las comas.
fn tokenize(args: &[String]) -> Result<Vec<Token>, String> {
    let text = args.join(" ");
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '[' {
            chars.next();
            let mut inner = String::new();
            loop {
                match chars.next() {
                    None => return Err("falta cerrar la lista con ]".into()),
                    Some(']') => break,
                    Some('[') => return Err("no se admiten listas dentro de listas".into()),
                    Some(c) => inner.push(c),
                }
            }
            if inner.trim().is_empty() {
                return Err("lista vacía: []".into());
            }
            let items: Vec<String> = inner.split(',').map(|s| s.trim().to_string()).collect();
            if items.iter().any(|s| s.is_empty()) {
                return Err(format!("elemento vacío en la lista [{inner}]"));
            }
            if let Some(bad) = items.iter().find(|s| s.contains(char::is_whitespace)) {
                return Err(format!("[{bad}]: falta una coma entre los elementos"));
            }
            tokens.push(Token::List(items));
        } else if c == ']' {
            return Err("] sin [ que lo abra".into());
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || c == '[' || c == ']' {
                    break;
                }
                word.push(c);
                chars.next();
            }
            if word.contains(',') {
                return Err(format!("[{word}]: las listas van entre corchetes, ej. [a, b]"));
            }
            tokens.push(Token::Word(word));
        }
    }
    Ok(tokens)
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Migrate {
        seeds: Option<Vec<String>>,
    },
    Run {
        steps: Vec<Step>,
        seeds: Option<Vec<String>>,
    },
    Rollback {
        step: Option<usize>,
    },
    Reset {
        force: bool,
    },
    Refresh {
        force: bool,
        seeds: Option<Vec<String>>,
    },
    Fresh {
        force: bool,
        seeds: Option<Vec<String>>,
    },
    Seed {
        ids: Vec<String>,
        force: bool,
    },
    Status {
        json: bool,
    },
    Unlock,
    Help,
}

impl Command {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut tokens = tokenize(args)?.into_iter();
        match tokens.next() {
            None => Err("falta el comando: migration, seed o status".into()),
            Some(Token::Word(w)) => match w.as_str() {
                "migration" => parse_migration(tokens.collect()),
                "seed" => parse_seed(tokens.collect()),
                "status" => parse_status(tokens.collect()),
                "help" | "-h" | "--help" => Ok(Command::Help),
                other => Err(format!("comando desconocido: {other}")),
            },
            Some(Token::List(_)) => Err("la lista va después de migration o seed".into()),
        }
    }
}

fn parse_migration(tokens: Vec<Token>) -> Result<Command, String> {
    let mut it = tokens.into_iter().peekable();
    let action = match it.peek() {
        Some(Token::Word(w)) if w != "seed" => {
            let Some(Token::Word(w)) = it.next() else {
                unreachable!()
            };
            w
        }
        Some(Token::List(_)) => {
            let Some(Token::List(items)) = it.next() else {
                unreachable!()
            };
            let steps = items.iter().map(|s| parse_step(s)).collect::<Result<Vec<_>, _>>()?;
            let seeds = parse_seed_tail(&mut it, "[...]")?;
            return Ok(Command::Run { steps, seeds });
        }
        _ => String::new(),
    };

    let mut force = false;
    let mut step = None;
    let mut json = false;
    let mut seeds = None;
    while let Some(tok) = it.next() {
        let Token::Word(w) = tok else {
            return Err("la lista va justo después de migration, o de seed".into());
        };
        match w.as_str() {
            "force" if matches!(action.as_str(), "reset" | "refresh" | "fresh") => force = true,
            "force" => return Err("force solo aplica a reset, refresh y fresh".into()),
            "step" if action == "rollback" => {
                let n = match it.next() {
                    Some(Token::Word(n)) => n,
                    _ => return Err("step requiere un número: rollback step 2".into()),
                };
                step = Some(match n.parse::<usize>() {
                    Ok(n) if n > 0 => n,
                    _ => return Err(format!("step inválido: {n}")),
                });
            }
            "step" => return Err("step solo aplica a rollback".into()),
            "json" if action == "status" => json = true,
            "json" => return Err("json solo aplica a status".into()),
            "seed" => {
                if !matches!(action.as_str(), "" | "refresh" | "fresh") {
                    return Err(format!("seed no aplica a {action}"));
                }
                seeds = Some(seed_list(it.next())?);
                if it.next().is_some() {
                    return Err("seed va al final".into());
                }
            }
            other => {
                return Err(if action.is_empty() {
                    format!("opción desconocida: {other}")
                } else {
                    format!("opción desconocida para {action}: {other}")
                });
            }
        }
    }

    Ok(match action.as_str() {
        "" => Command::Migrate { seeds },
        "rollback" => Command::Rollback { step },
        "reset" => Command::Reset { force },
        "refresh" => Command::Refresh { force, seeds },
        "fresh" => Command::Fresh { force, seeds },
        "status" => Command::Status { json },
        "unlock" => Command::Unlock,
        other => return Err(format!("acción desconocida: migration {other}")),
    })
}

/// Después de `migration [...]` solo se admite `seed [...]`.
fn parse_seed_tail(it: &mut impl Iterator<Item = Token>, after: &str) -> Result<Option<Vec<String>>, String> {
    match it.next() {
        None => Ok(None),
        Some(Token::Word(w)) if w == "seed" => {
            let seeds = seed_list(it.next())?;
            if it.next().is_some() {
                return Err("seed va al final".into());
            }
            Ok(Some(seeds))
        }
        Some(_) => Err(format!("con {after} solo se admite seed al final")),
    }
}

/// Lo que sigue a `seed`: nada (los pendientes) o una lista `[s<id>, ...]`.
fn seed_list(tok: Option<Token>) -> Result<Vec<String>, String> {
    match tok {
        None => Ok(Vec::new()),
        Some(Token::List(items)) => items.iter().map(|s| seed_id(s)).collect(),
        Some(Token::Word(w)) => Err(format!("después de seed solo va una lista [s<id>, ...], no {w}")),
    }
}

fn parse_seed(tokens: Vec<Token>) -> Result<Command, String> {
    let mut ids = Vec::new();
    let mut force = false;
    for tok in tokens {
        match tok {
            Token::List(items) if ids.is_empty() => {
                ids = items.iter().map(|s| seed_id(s)).collect::<Result<_, _>>()?;
            }
            Token::List(_) => return Err("seed admite una sola lista".into()),
            Token::Word(w) if w == "force" => force = true,
            Token::Word(w) => return Err(format!("opción desconocida para seed: {w}")),
        }
    }
    if force && ids.is_empty() {
        return Err("force solo aplica a seed [...]".into());
    }
    Ok(Command::Seed { ids, force })
}

fn parse_status(tokens: Vec<Token>) -> Result<Command, String> {
    match tokens.as_slice() {
        [] => Ok(Command::Status { json: false }),
        [Token::Word(w)] if w == "json" => Ok(Command::Status { json: true }),
        _ => Err("status solo admite json".into()),
    }
}

/// `m<id>` = up, `-m<id>` = down. El id se guarda sin la `m`.
fn parse_step(item: &str) -> Result<Step, String> {
    let (down, rest) = match item.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, item),
    };
    let id = rest
        .strip_prefix('m')
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("[{item}]: una migración se escribe m<id> o -m<id>, ej. m261122_1401_create_users"))?;
    Ok(if down {
        Step::Down(id.to_string())
    } else {
        Step::Up(id.to_string())
    })
}

/// `s<id>`. El id se guarda sin la `s`.
fn seed_id(item: &str) -> Result<String, String> {
    item.strip_prefix('s')
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("[{item}]: un seed se escribe s<id>, ej. s261122_1501_users_admin"))
}

#[cfg(test)]
mod tests {
    use super::{Command, Step, Token, tokenize};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn parse(list: &[&str]) -> Result<Command, String> {
        Command::parse(&args(list))
    }

    fn up(id: &str) -> Step {
        Step::Up(id.into())
    }

    fn down(id: &str) -> Step {
        Step::Down(id.into())
    }

    #[test]
    fn tokenizer_une_lo_que_corta_la_shell() {
        // bash: migration [ma, -mb] → "migration", "[ma,", "-mb]"
        assert_eq!(
            tokenize(&args(&["migration", "[ma,", "-mb]", "seed"])),
            Ok(vec![
                Token::Word("migration".into()),
                Token::List(vec!["ma".into(), "-mb".into()]),
                Token::Word("seed".into()),
            ])
        );
        // comillas con saltos de línea
        assert_eq!(
            tokenize(&args(&["seed", "[\n  sa ,\n  sb\n]"])),
            Ok(vec![
                Token::Word("seed".into()),
                Token::List(vec!["sa".into(), "sb".into()]),
            ])
        );
        assert!(tokenize(&args(&["[a, b"])).is_err());
        assert!(tokenize(&args(&["a]"])).is_err());
        assert!(tokenize(&args(&["[]"])).is_err());
        assert!(tokenize(&args(&["[a,,b]"])).is_err());
        assert!(tokenize(&args(&["[a b]"])).is_err());
        assert!(tokenize(&args(&["[a,[b]]"])).is_err());
        assert!(tokenize(&args(&["a,b"])).is_err());
    }

    #[test]
    fn migration() {
        assert_eq!(parse(&["migration"]), Ok(Command::Migrate { seeds: None }));
        assert_eq!(
            parse(&["migration", "seed"]),
            Ok(Command::Migrate { seeds: Some(vec![]) })
        );
        assert_eq!(
            parse(&["migration", "seed", "[s261122_1501_a]"]),
            Ok(Command::Migrate {
                seeds: Some(vec!["261122_1501_a".into()])
            })
        );
        assert_eq!(parse(&["migration", "rollback"]), Ok(Command::Rollback { step: None }));
        assert_eq!(
            parse(&["migration", "rollback", "step", "2"]),
            Ok(Command::Rollback { step: Some(2) })
        );
        assert_eq!(
            parse(&["migration", "reset", "force"]),
            Ok(Command::Reset { force: true })
        );
        assert_eq!(
            parse(&["migration", "refresh", "seed"]),
            Ok(Command::Refresh {
                force: false,
                seeds: Some(vec![])
            })
        );
        assert_eq!(
            parse(&["migration", "fresh", "force", "seed", "[sa, sb]"]),
            Ok(Command::Fresh {
                force: true,
                seeds: Some(vec!["a".into(), "b".into()])
            })
        );
        assert_eq!(
            parse(&["migration", "status", "json"]),
            Ok(Command::Status { json: true })
        );
        assert_eq!(parse(&["status"]), Ok(Command::Status { json: false }));
        assert_eq!(parse(&["migration", "unlock"]), Ok(Command::Unlock));
    }

    #[test]
    fn migration_errores() {
        assert!(parse(&[]).is_err());
        assert!(parse(&["migration", "rollback", "seed"]).is_err());
        assert!(parse(&["migration", "rollback", "step"]).is_err());
        assert!(parse(&["migration", "rollback", "step", "0"]).is_err());
        assert!(parse(&["migration", "step", "2"]).is_err());
        assert!(parse(&["migration", "rollback", "force"]).is_err());
        assert!(parse(&["migration", "seed", "force"]).is_err());
        assert!(parse(&["migration", "seed", "[sa]", "refresh"]).is_err());
        assert!(parse(&["migration", "seed", "[ma]"]).is_err());
        assert!(parse(&["migration", "--seed"]).is_err());
        assert!(parse(&["migration", "nada"]).is_err());
    }

    #[test]
    fn migration_lista() {
        assert_eq!(
            parse(&[
                "migration",
                "[-m261122_1401_create_users,",
                "m261122_1401_create_users]"
            ]),
            Ok(Command::Run {
                steps: vec![down("261122_1401_create_users"), up("261122_1401_create_users")],
                seeds: None,
            })
        );
        assert_eq!(
            parse(&["migration", "[ma]", "seed", "[sb]"]),
            Ok(Command::Run {
                steps: vec![up("a")],
                seeds: Some(vec!["b".into()]),
            })
        );
        assert_eq!(
            parse(&["migration", "[ma]", "seed"]),
            Ok(Command::Run {
                steps: vec![up("a")],
                seeds: Some(vec![]),
            })
        );
        // sin la m, o con flags
        assert!(parse(&["migration", "[261122_1401_create_users]"]).is_err());
        assert!(parse(&["migration", "[-a]"]).is_err());
        assert!(parse(&["migration", "[m]"]).is_err());
        assert!(parse(&["migration", "[ma]", "force"]).is_err());
        assert!(parse(&["migration", "[ma]", "rollback"]).is_err());
        assert!(parse(&["migration", "[ma]", "[mb]"]).is_err());
    }

    #[test]
    fn seed() {
        assert_eq!(
            parse(&["seed"]),
            Ok(Command::Seed {
                ids: vec![],
                force: false
            })
        );
        assert_eq!(
            parse(&["seed", "[s261122_1501_a,", "s261122_1502_b]", "force"]),
            Ok(Command::Seed {
                ids: vec!["261122_1501_a".into(), "261122_1502_b".into()],
                force: true
            })
        );
        assert!(parse(&["seed", "force"]).is_err());
        assert!(parse(&["seed", "[261122_1501_a]"]).is_err());
        assert!(parse(&["seed", "[sa]", "[sb]"]).is_err());
        assert!(parse(&["seed", "refresh"]).is_err());
    }
}
