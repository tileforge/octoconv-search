use std::{env, fs, io, path::PathBuf, time::Duration};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

fn secret(key: &str) -> Result<String, &'static str> {
    let path = env::var_os(key).ok_or("missing secret file path")?;
    let value = fs::read_to_string(path).map_err(|_| "cannot read secret file")?;
    let value = value.trim_end_matches(['\n', '\r']);
    if value.is_empty() {
        return Err("empty secret file");
    }
    Ok(value.to_owned())
}

fn database() -> Result<PgConnectOptions, &'static str> {
    if let Ok(url) = env::var("DATABASE_URL") {
        return url.parse().map_err(|_| "invalid DATABASE_URL");
    }
    let port = env::var("DB_PORT")
        .unwrap_or_else(|_| "5432".into())
        .parse()
        .map_err(|_| "invalid DB_PORT")?;
    Ok(PgConnectOptions::new()
        .host(&env::var("DB_HOST").map_err(|_| "missing DB_HOST")?)
        .port(port)
        .username(&env::var("DB_USER").map_err(|_| "missing DB_USER")?)
        .database(&env::var("DB_NAME").map_err(|_| "missing DB_NAME")?)
        .password(&secret("DB_PASSWORD_FILE")?))
}

enum Transport {
    Tcp,
    #[cfg(unix)]
    Unix(PathBuf),
}

impl Transport {
    fn configured() -> Result<Self, &'static str> {
        match env::var_os("SEARCH_SOCKET").map(PathBuf::from) {
            None => Ok(Self::Tcp),
            #[cfg(unix)]
            Some(path) if path.is_absolute() && path.file_name().is_some() => Ok(Self::Unix(path)),
            Some(_) => Err("SEARCH_SOCKET requires an absolute Unix socket path"),
        }
    }

    async fn healthcheck(&self) -> io::Result<()> {
        match self {
            Self::Tcp => probe(TcpStream::connect("127.0.0.1:8080").await?).await,
            #[cfg(unix)]
            Self::Unix(path) => probe(UnixStream::connect(path).await?).await,
        }
    }
}

async fn probe(mut stream: impl AsyncRead + AsyncWrite + Unpin) -> io::Result<()> {
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    const OK: &[u8] = b"HTTP/1.1 200 ";
    let mut status = [0; OK.len()];
    stream.read_exact(&mut status).await?;
    if status != OK {
        return Err(io::Error::other("unhealthy"));
    }
    Ok(())
}

#[cfg(unix)]
async fn bind_socket(path: &std::path::Path) -> io::Result<UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    // Serialize the stale check, unlink and bind across concurrent starts.
    let directory = fs::File::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    if directory.metadata()?.permissions().mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    directory.try_lock()?;
    if let Ok(metadata) = path.symlink_metadata()
        && metadata.file_type().is_socket()
        && let Err(err) = UnixStream::connect(path).await
        && err.kind() == io::ErrorKind::ConnectionRefused
    {
        fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let transport = Transport::configured()?;
    if env::args().nth(1).as_deref() == Some("healthcheck") {
        return timeout(Duration::from_secs(4), transport.healthcheck())
            .await
            .map_err(|_| "health check timed out")?
            .map_err(|_| "health check failed");
    }
    let token = secret("SEARCH_TOKEN_FILE")?;
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(3))
        .connect_with(database()?)
        .await
        .map_err(|_| "database connection failed")?;
    let app = octoconv_search::app(pool, &token).await?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| "cannot register termination handler")?;
    let shutdown = async move {
        #[cfg(unix)]
        tokio::select! {
            _ = terminate.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    };
    match transport {
        Transport::Tcp => {
            let listener = TcpListener::bind("0.0.0.0:8080")
                .await
                .map_err(|_| "cannot bind port 8080")?;
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
        }
        #[cfg(unix)]
        Transport::Unix(path) => {
            let listener = bind_socket(&path)
                .await
                .map_err(|_| "cannot bind SEARCH_SOCKET")?;
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await
        }
    }
    .map_err(|_| "server error")
}
