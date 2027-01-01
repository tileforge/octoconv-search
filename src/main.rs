use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    time::Duration,
};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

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

fn healthcheck() -> std::io::Result<()> {
    let mut stream = TcpStream::connect("127.0.0.1:8080")?;
    stream.set_read_timeout(Some(Duration::from_secs(4)))?;
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status)?;
    if !status.starts_with("HTTP/1.1 200 ") {
        return Err(std::io::Error::other("unhealthy"));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    if env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck().map_err(|_| "health check failed");
    }
    let token = secret("SEARCH_TOKEN_FILE")?;
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(3))
        .connect_with(database()?)
        .await
        .map_err(|_| "database connection failed")?;
    let app = octoconv_search::app(pool, &token).await?;
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8080")
        .await
        .map_err(|_| "cannot bind port 8080")?;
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
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|_| "server error")
}
