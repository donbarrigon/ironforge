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

use std::io::{BufRead, Write};

use super::migration::DynMigration;
use super::models::SeedResult;
use super::runner::Migrator;
use super::seeder::DynSeeder;
use crate::db::mongo_odm::ODMongo;
use crate::{ForgeError, env};

const HELP: &str = "\
Uso: migrate <comando> [opciones]

Comandos:
  migrate              Ejecuta las migraciones pendientes (por defecto)
  migrate --seed       Migra y después corre los seeds pendientes
  rollback             Revierte el último batch
  rollback --step N    Revierte las últimas N migraciones
  reset                Revierte todas las migraciones
  fresh                Borra todas las colecciones y ejecuta todas las migraciones
  fresh --seed         fresh y después corre todos los seeds
  seed                 Corre los seeds nuevos y los que fallaron
  seed --id ID         Corre solo ese seed, aunque ya haya corrido
  status               Lista las migraciones, los seeds y su estado
  unlock               Libera el lock si quedó tomado
  help                 Muestra esta ayuda

Opciones:
  --force              No pide confirmación con debug: false (reset, fresh, seed --id)

Con debug: false los seeds marcados con is_only_dev() no corren.";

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
        Command::Migrate { seed: false } => {
            migrator.migrate().await?;
        }
        Command::Migrate { seed: true } => {
            migrator.migrate_and_seed().await?;
        }
        Command::Seed { id: None, .. } => {
            migrator.seed(None).await?;
        }
        Command::Seed { id: Some(id), force } => {
            if confirm(
                &format!("Esto vuelve a correr el seed [{id}] aunque ya haya corrido."),
                force,
            ) {
                migrator.seed(Some(&id)).await?;
            }
        }
        Command::Rollback { step } => {
            migrator.rollback(step).await?;
        }
        Command::Reset { force } => {
            if confirm("Esto revierte TODAS las migraciones.", force) {
                migrator.reset().await?;
            }
        }
        Command::Fresh { force, seed } => {
            if confirm("Esto BORRA todas las colecciones de la base.", force) {
                migrator.fresh(seed).await?;
            }
        }
        Command::Status => {
            let list = migrator.status().await?;
            if list.is_empty() {
                println!("No hay migraciones.");
            }
            println!("{:<10} {:<6} {}", "Estado", "Batch", "Migración");
            for s in list {
                let state = match (s.batch.is_some(), s.in_code) {
                    (true, true) => "Ejecutada",
                    (false, _) => "Pendiente",
                    (true, false) => "Sin código",
                };
                let batch = s.batch.map(|b| b.to_string()).unwrap_or_default();
                println!("{state:<10} {batch:<6} {}", s.migration_id);
            }

            let seeds = migrator.seed_status().await?;
            if !seeds.is_empty() {
                println!("\n{:<10} {:<8} {}", "Estado", "Intentos", "Seed");
                for s in seeds {
                    let state = match (s.status, s.in_code) {
                        (_, false) => "Sin código",
                        (None, _) => "Pendiente",
                        (Some(SeedResult::Ok), _) => "Ejecutado",
                        (Some(SeedResult::Error), _) => "Error",
                    };
                    let dev = if s.only_dev { " (solo dev)" } else { "" };
                    println!("{state:<10} {:<8} {}{dev}", s.attempts, s.seed_id);
                    if let (Some(SeedResult::Error), Some(err)) = (s.status, &s.error) {
                        println!("{:<19} ↳ {}", "", err.lines().next().unwrap_or_default());
                    }
                }
            }
        }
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

/// Pide confirmación salvo en debug o con `--force`.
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

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Migrate { seed: bool },
    Seed { id: Option<String>, force: bool },
    Rollback { step: Option<usize> },
    Reset { force: bool },
    Fresh { force: bool, seed: bool },
    Status,
    Unlock,
    Help,
}

impl Command {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut name = None;
        let mut step = None;
        let mut force = false;
        let mut seed = false;
        let mut id = None;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--force" => force = true,
                "--seed" => seed = true,
                "--id" => id = Some(it.next().ok_or("--id requiere un seed_id")?.clone()),
                a if a.starts_with("--id=") => id = Some(a["--id=".len()..].to_string()),
                "--step" => {
                    let n = it.next().ok_or("--step requiere un número")?;
                    step = Some(parse_step(n)?);
                }
                a if a.starts_with("--step=") => step = Some(parse_step(&a["--step=".len()..])?),
                a if a.starts_with("--") => return Err(format!("opción desconocida: {a}")),
                a if name.is_none() => name = Some(a.trim_start_matches("migrate:").to_string()),
                a => return Err(format!("argumento de más: {a}")),
            }
        }
        let name = name.unwrap_or_else(|| "migrate".into());
        if step.is_some() && name != "rollback" {
            return Err("--step solo aplica a rollback".into());
        }
        if seed && name != "migrate" && name != "fresh" {
            return Err("--seed solo aplica a migrate y fresh".into());
        }
        if id.as_deref() == Some("") {
            return Err("--id requiere un seed_id".into());
        }
        if id.is_some() && name != "seed" {
            return Err("--id solo aplica a seed".into());
        }
        Ok(match name.as_str() {
            "migrate" => Command::Migrate { seed },
            "seed" => Command::Seed { id, force },
            "rollback" => Command::Rollback { step },
            "reset" => Command::Reset { force },
            "fresh" => Command::Fresh { force, seed },
            "status" => Command::Status,
            "unlock" => Command::Unlock,
            "help" | "-h" | "--help" => Command::Help,
            other => return Err(format!("comando desconocido: {other}")),
        })
    }
}

fn parse_step(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("--step inválido: {s}")),
    }
}

#[cfg(test)]
mod tests {
    use super::Command;

    fn parse(args: &[&str]) -> Result<Command, String> {
        Command::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn comandos() {
        assert_eq!(parse(&[]), Ok(Command::Migrate { seed: false }));
        assert_eq!(parse(&["--seed"]), Ok(Command::Migrate { seed: true }));
        assert_eq!(parse(&["seed"]), Ok(Command::Seed { id: None, force: false }));
        assert_eq!(
            parse(&["seed", "--id", "261122_1501_users_admin"]),
            Ok(Command::Seed {
                id: Some("261122_1501_users_admin".into()),
                force: false
            })
        );
        assert_eq!(
            parse(&["migrate:seed", "--id=261122_1501_users_admin", "--force"]),
            Ok(Command::Seed {
                id: Some("261122_1501_users_admin".into()),
                force: true
            })
        );
        assert!(parse(&["seed", "--id"]).is_err());
        assert!(parse(&["migrate", "--id", "x"]).is_err());
        assert!(parse(&["rollback", "--seed"]).is_err());
        assert_eq!(parse(&["rollback"]), Ok(Command::Rollback { step: None }));
        assert_eq!(
            parse(&["rollback", "--step", "2"]),
            Ok(Command::Rollback { step: Some(2) })
        );
        assert_eq!(
            parse(&["migrate:rollback", "--step=3"]),
            Ok(Command::Rollback { step: Some(3) })
        );
        assert_eq!(
            parse(&["fresh", "--force"]),
            Ok(Command::Fresh {
                force: true,
                seed: false
            })
        );
        assert_eq!(
            parse(&["fresh", "--seed"]),
            Ok(Command::Fresh {
                force: false,
                seed: true
            })
        );
        assert!(parse(&["migrate", "--step", "2"]).is_err());
        assert!(parse(&["rollback", "--step", "0"]).is_err());
        assert!(parse(&["nada"]).is_err());
    }
}
