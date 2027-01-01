mod ranking;
mod store;

use std::{collections::HashSet, sync::Arc};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{get, post},
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error},
};
use serde_json::value::RawValue;
use sqlx::PgPool;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use ranking::Descriptor;
use store::{Postgres, Store};

type Backend = Arc<dyn Store>;
type Result<T> = std::result::Result<T, StatusCode>;

pub async fn app(pool: PgPool, token: &str) -> std::result::Result<Router, &'static str> {
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("invalid search token");
    }
    let backend: Backend = Arc::new(Postgres::migrate(pool).await?);
    let bearer = format!("Bearer {token}").into_bytes();
    let protected = Router::new()
        .route("/metrics", get(metrics))
        .nest(
            "/v1/clients/{client}",
            Router::new()
                .route("/claim", post(claim))
                .route("/complete", post(complete))
                .route("/forget", post(forget))
                .route("/reset", post(reset))
                .route("/query", post(query)),
        )
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let mut auth = req.headers().get_all(header::AUTHORIZATION).iter();
            let valid = auth
                .next()
                .is_some_and(|value| bool::from(value.as_bytes().ct_eq(&bearer)))
                && auth.next().is_none();
            async move {
                if valid {
                    next.run(req).await
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }
        }));
    Ok(protected.route("/healthz", get(health)).with_state(backend))
}

// Serde can decode structs from positional arrays. Require JSON objects on
// the wire and deserialize directly so duplicate fields are never collapsed.
fn parse_object<T: DeserializeOwned>(raw: &RawValue) -> std::result::Result<T, serde_json::Error> {
    if !raw.get().starts_with('{') {
        return Err(serde_json::Error::custom("expected object"));
    }
    serde_json::from_str(raw.get())
}

fn objects<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> std::result::Result<Vec<T>, D::Error> {
    Vec::<&RawValue>::deserialize(deserializer)?
        .into_iter()
        .map(|raw| parse_object(raw).map_err(D::Error::custom))
        .collect()
}

// Optional fields can be absent, but must have the specified type when present.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

struct Body<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = StatusCode;
    async fn from_request(req: Request, state: &S) -> Result<Self> {
        let Json(raw) = Json::<Box<RawValue>>::from_request(req, state)
            .await
            .map_err(|e| e.status())?;
        parse_object(&raw)
            .map(Self)
            .map_err(|_| StatusCode::BAD_REQUEST)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    id: Uuid,
    version: Uuid,
    step: bool,
}

fn validate_catalog(client: Uuid, files: &[File]) -> Result<()> {
    let mut ids = HashSet::new();
    if client.is_nil()
        || files.len() > 1000
        || files
            .iter()
            .any(|f| f.id.is_nil() || f.version.is_nil() || !ids.insert(f.id))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    #[serde(deserialize_with = "objects")]
    files: Vec<File>,
    cad: bool,
}

#[derive(Serialize)]
struct Claimed {
    item: Option<Item>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Item {
    id: Uuid,
    version: Uuid,
    lease: Uuid,
    need_hash: bool,
    need_cad: bool,
    job_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Complete {
    id: Uuid,
    version: Uuid,
    lease: Uuid,
    #[serde(default, deserialize_with = "present")]
    sha256: Option<String>,
    #[serde(default, deserialize_with = "present")]
    job_id: Option<Uuid>,
    #[serde(default, deserialize_with = "present")]
    fingerprint: Option<Descriptor>,
    retry_seconds: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Forget {
    id: Uuid,
    version: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reset {}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Duplicates,
    Size,
    Shape,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    id: Uuid,
    version: Uuid,
    mode: Mode,
    limit: u8,
    #[serde(deserialize_with = "objects")]
    files: Vec<File>,
}

#[derive(Serialize)]
struct Results {
    status: &'static str,
    indexed: i64,
    matches: Vec<Match>,
}

#[derive(Serialize)]
struct Match {
    id: Uuid,
    version: Uuid,
    r#match: &'static str,
    score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    scale: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    holes_delta: Option<i32>,
}

async fn health(State(store): State<Backend>) -> Result<StatusCode> {
    store.health().await?;
    Ok(StatusCode::OK)
}

async fn metrics(State(store): State<Backend>) -> Result<impl IntoResponse> {
    let (files, hashes, shapes) = store.counts().await?;
    let metrics = format!(
        "# TYPE octoconv_search_files gauge\noctoconv_search_files {files}\n\
         # TYPE octoconv_search_hashes gauge\noctoconv_search_hashes {hashes}\n\
         # TYPE octoconv_search_fingerprints gauge\noctoconv_search_fingerprints {shapes}\n"
    );
    Ok((
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        metrics,
    ))
}

async fn claim(
    State(store): State<Backend>,
    Path(client): Path<Uuid>,
    Body(input): Body<Claim>,
) -> Result<Json<Claimed>> {
    validate_catalog(client, &input.files)?;
    Ok(Json(Claimed {
        item: store.claim(client, input).await?,
    }))
}

async fn complete(
    State(store): State<Backend>,
    Path(client): Path<Uuid>,
    Body(input): Body<Complete>,
) -> Result<StatusCode> {
    if client.is_nil()
        || input.id.is_nil()
        || input.version.is_nil()
        || input.lease.is_nil()
        || input.sha256.as_ref().is_some_and(|s| {
            s.len() != 64
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        || input.job_id.is_some_and(|id| id.is_nil())
        || !matches!(input.retry_seconds, -1 | 0 | 2 | 30)
        || (input.retry_seconds == 2 && input.job_id.is_none())
        || (input.job_id.is_some() && !matches!(input.retry_seconds, 2 | 30))
        || (input.fingerprint.is_some() && input.retry_seconds != 0)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    store.complete(client, input).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn forget(
    State(store): State<Backend>,
    Path(client): Path<Uuid>,
    Body(input): Body<Forget>,
) -> Result<StatusCode> {
    if client.is_nil() || input.id.is_nil() || input.version.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    store.forget(client, input).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn reset(
    State(store): State<Backend>,
    Path(client): Path<Uuid>,
    Body(_): Body<Reset>,
) -> Result<StatusCode> {
    if client.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    store.reset(client).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn query(
    State(store): State<Backend>,
    Path(client): Path<Uuid>,
    Body(input): Body<Query>,
) -> Result<Json<Results>> {
    validate_catalog(client, &input.files)?;
    if !(1..=20).contains(&input.limit)
        || !input
            .files
            .iter()
            .any(|f| f.id == input.id && f.version == input.version)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(Json(store.query(client, input).await?))
}
