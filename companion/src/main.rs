use base64::Engine;
use std::{
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use x3_companion::{
    auth::Auth,
    db::Database,
    server::{self, App},
};
fn var(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.into())
}
fn data_dir() -> PathBuf {
    PathBuf::from(var("X3_DATA_DIR", "data"))
}
/// Once a day: a checked backup, then old finished jobs go.
async fn maintenance(db: Arc<Database>, directory: PathBuf) {
    let mut last_day = -1;
    loop {
        let day = x3_companion::now() / 86400;
        if day != last_day {
            let (db, folder) = (db.clone(), directory.join("backups"));
            let work = tokio::task::spawn_blocking(move || daily(&db, &folder, day).is_ok());
            if matches!(work.await, Ok(true)) {
                last_day = day;
            } else {
                eprintln!("Daily backup or retention failed; will retry.");
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}
fn daily(db: &Database, folder: &Path, day: i64) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(folder)?;
    let path = folder.join(format!("inbox-{day:010}.sqlite"));
    if !path.exists() {
        // Under its own name only once checked, so a stop half way leaves
        // nothing that looks like a backup.
        let part = folder.join("unfinished");
        if part.exists() {
            std::fs::remove_file(&part)?;
        }
        db.backup(&part)?;
        Database::restore_check(&part)?;
        std::fs::rename(&part, &path)?;
    }
    let mut backups: Vec<_> = std::fs::read_dir(folder)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("inbox-") && n.ends_with(".sqlite"))
        })
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(7);
    for p in backups.into_iter().take(excess) {
        std::fs::remove_file(p)?;
    }
    db.prune(30)?;
    Ok(())
}
#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "restore-check") && args.len() == 2 {
        let count = Database::restore_check(Path::new(&args[1]))?;
        println!("Backup verified: {count} payloads.");
        return Ok(());
    }
    let directory = data_dir();
    std::fs::create_dir_all(&directory)?;
    let quota = var("X3_QUOTA_BYTES", "536870912").parse()?;
    let db = Arc::new(Database::open(directory.join("inbox.sqlite"), quota)?);
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words[..] {
        ["device", "add", name] => {
            let mut random = [0; 32];
            getrandom::fill(&mut random).map_err(|_| "Random source unavailable")?;
            let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
            db.add_device(name, &token)?;
            println!("{token}");
            Ok(())
        }
        ["backup", path] => {
            db.backup(Path::new(path))?;
            println!("Backup complete.");
            Ok(())
        }
        ["serve"] => serve(db, directory, false).await,
        ["serve", "--dev-insecure"] => serve(db, directory, true).await,
        _ => Err("usage: x3-companion serve [--dev-insecure] | device add NAME | backup PATH | restore-check PATH".into()),
    }
}
/// Docker stops a container with SIGTERM; Ctrl-C is for a terminal.
async fn stopped() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = term.recv() => Ok(()),
        r = tokio::signal::ctrl_c() => r,
    }
}
async fn serve(
    db: Arc<Database>,
    directory: PathBuf,
    dev: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let public: SocketAddr = var("X3_PUBLIC_BIND", "127.0.0.1:8787").parse()?;
    let device: SocketAddr = var("X3_DEVICE_BIND", "127.0.0.1:8788").parse()?;
    let signed: Option<SocketAddr> = env::var("X3_SIGNED_BIND")
        .ok()
        .map(|v| v.parse())
        .transpose()?;
    let need = |name: &str| env::var(name).map_err(|_| format!("Set {name}"));
    let auth = if dev {
        if !device.ip().is_loopback() {
            return Err("Development listeners must use loopback".into());
        }
        Auth::dev(public, &need("X3_DEV_TOKEN")?)?
    } else {
        Auth::access(&need("X3_ACCESS_TEAM")?, &need("X3_ACCESS_AUD")?)?
    };
    if db.device()?.is_null() {
        return Err("Add the device before starting the server".into());
    }
    let public_listener = tokio::net::TcpListener::bind(public).await?;
    let device_listener = tokio::net::TcpListener::bind(device).await?;
    let signed_listener = match signed {
        Some(s) => Some(tokio::net::TcpListener::bind(s).await?),
        None => None,
    };
    db.restart()?;
    let mut app = App::new(db.clone(), auth)?;
    app.fonts = env::var_os("X3_FONT_DIR").map(PathBuf::from);
    tokio::spawn(server::worker(app.clone()));
    tokio::spawn(maintenance(db, directory));
    println!("Public listener: {public}; device listener: {device}");
    if let Some(s) = signed {
        println!("Signed device listener (for the proxy): {s}");
    }
    let signed_app = app.clone();
    let signed_server = async move {
        match signed_listener {
            Some(l) => axum::serve(l, server::device_signed(signed_app)).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        r = signed_server => r?,
        r = axum::serve(public_listener, server::public(app.clone())) => r?,
        r = axum::serve(device_listener, server::device(app)) => r?,
        r = stopped() => r?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_cut_short_is_made_again() {
        let folder = env::temp_dir().join(format!("x3-daily-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let db = Database::open(folder.join("db"), 1 << 20).unwrap();
        let backups = folder.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(backups.join("unfinished"), "half").unwrap();
        for day in 1..=9 {
            daily(&db, &backups, day).unwrap();
            daily(&db, &backups, day).unwrap();
        }
        let mut names: Vec<_> = std::fs::read_dir(&backups)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.len(), 7);
        assert_eq!(names[0], "inbox-0000000003.sqlite");
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
