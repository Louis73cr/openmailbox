//! `mail-web` serves the web build; `mail-web user add|passwd|remove <name>` manages its users.

use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::process::{Command, ExitCode};

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.into())
}

/// From the terminal without echo, or the first line of stdin (scripts).
fn read_password() -> String {
    let terminal = std::io::stdin().is_terminal();
    if terminal {
        eprint!("Mot de passe : ");
        let _ = std::io::stderr().flush();
        let _ = Command::new("stty").arg("-echo").status();
    }
    let mut password = String::new();
    let _ = std::io::stdin().lock().read_line(&mut password);
    if terminal {
        let _ = Command::new("stty").arg("echo").status();
        eprintln!();
    }
    password.trim_end_matches(['\r', '\n']).to_owned()
}

fn users(root: &Path, args: &[String]) -> ExitCode {
    let (Some(action), Some(name)) = (args.first(), args.get(1)) else {
        eprintln!("usage: mail-web user add|passwd|remove <name>   (DATA_DIR={})", root.display());
        return ExitCode::FAILURE;
    };
    if !mail_web::valid_name(name) {
        eprintln!("nom invalide : lettres, chiffres et ._-@, sans point au début");
        return ExitCode::FAILURE;
    }
    let result = match action.as_str() {
        "add" | "passwd" => {
            let password = read_password();
            if password.len() < 8 {
                eprintln!("mot de passe trop court (8 caractères minimum)");
                return ExitCode::FAILURE;
            }
            mail_web::set_password(root, name, &password)
        }
        "remove" => mail_web::remove_user(root, name).map(|removed| {
            if !removed {
                eprintln!("{name} n'existe pas");
            }
        }),
        _ => {
            eprintln!("action inconnue : {action}");
            return ExitCode::FAILURE;
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let data_dir = env("DATA_DIR", "/data");
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("user") {
        return users(Path::new(&data_dir), &args[1..]);
    }
    let router = mail_web::router(mail_web::Options {
        data_dir: data_dir.into(),
        web_dir: env("WEB_DIR", "/web").into(),
        // Trusted only behind a proxy that sets it (Authentik forward-auth); unset = no header trust.
        user_header: env("USER_HEADER", ""),
        single_user: std::env::var("SINGLE_USER").ok(),
        access_token: None,
        oidc: match (std::env::var("OIDC_ISSUER"), std::env::var("OIDC_CLIENT_ID")) {
            (Ok(issuer), Ok(client_id)) => Some(mail_web::OidcConfig { issuer, client_id }),
            _ => None,
        },
    });
    let address = env("LISTEN", "0.0.0.0:8080");
    let listener = tokio::net::TcpListener::bind(&address).await.unwrap();
    println!("open mailbox web on {address}");
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .unwrap();
    ExitCode::SUCCESS
}
