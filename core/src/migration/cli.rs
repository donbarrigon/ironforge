//! Entrada del binario de migraciones de la app (`src/bin/migrate/main.rs`):
//!
//! ```ignore
//! mod migrations;
//!
//! #[tokio::main]
//! async fn main() {
//!     ironforge::migration::run(migrations::migrations()).await;
//! }
//! ```

use std::io::{BufRead, Write};

use super::migration::DynMigration;
use super::runner::Migrator;
use crate::db::mongo_odm::ODMongo;
use crate::{ForgeError, env};

const HELP: &str = "\
Uso: migrate <comando> [opciones]

Comandos:
  migrate              Ejecuta las migraciones pendientes (por defecto)
  rollback             Revierte el último batch
  rollback --step N    Revierte las últimas N migraciones
  reset                Revierte todas las migraciones
  fresh                Borra todas las colecciones y ejecuta todas las migraciones
  status               Lista las migraciones y su estado
  unlock               Libera el lock si quedó tomado
  help                 Muestra esta ayuda

Opciones:
  --force              No pide confirmación en reset/fresh con debug: false";

/// Lee los argumentos, inicializa lo mínimo (env, log, Mongo) y ejecuta el
/// comando. Termina el proceso con código 1 si algo falla.
pub async fn run(migrations: Vec<Box<dyn DynMigration>>) {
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

    if let Err(e) = execute(cmd, migrations).await {
        eprintln!("✗ {}", e.message);
        std::process::exit(1);
    }
}

async fn execute(cmd: Command, migrations: Vec<Box<dyn DynMigration>>) -> Result<(), ForgeError> {
    ODMongo::init().await?;
    let migrator = Migrator::new(migrations).await?;

    match cmd {
        Command::Migrate => {
            migrator.migrate().await?;
        }
        Command::Rollback { step } => {
            migrator.rollback(step).await?;
        }
        Command::Reset { force } => {
            if confirm("Esto revierte TODAS las migraciones.", force) {
                migrator.reset().await?;
            }
        }
        Command::Fresh { force } => {
            if confirm("Esto BORRA todas las colecciones de la base.", force) {
                migrator.fresh().await?;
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
    Migrate,
    Rollback { step: Option<usize> },
    Reset { force: bool },
    Fresh { force: bool },
    Status,
    Unlock,
    Help,
}

impl Command {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut name = None;
        let mut step = None;
        let mut force = false;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--force" => force = true,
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
        Ok(match name.as_str() {
            "migrate" => Command::Migrate,
            "rollback" => Command::Rollback { step },
            "reset" => Command::Reset { force },
            "fresh" => Command::Fresh { force },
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
        assert_eq!(parse(&[]), Ok(Command::Migrate));
        assert_eq!(parse(&["rollback"]), Ok(Command::Rollback { step: None }));
        assert_eq!(
            parse(&["rollback", "--step", "2"]),
            Ok(Command::Rollback { step: Some(2) })
        );
        assert_eq!(
            parse(&["migrate:rollback", "--step=3"]),
            Ok(Command::Rollback { step: Some(3) })
        );
        assert_eq!(parse(&["fresh", "--force"]), Ok(Command::Fresh { force: true }));
        assert!(parse(&["migrate", "--step", "2"]).is_err());
        assert!(parse(&["rollback", "--step", "0"]).is_err());
        assert!(parse(&["nada"]).is_err());
    }
}
