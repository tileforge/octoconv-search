use async_trait::async_trait;
use axum::http::StatusCode;
use sqlx::{PgPool, Postgres as Pg, Transaction, types::Json};
use uuid::Uuid;

use crate::{Claim, Complete, Forget, Item, Match, Mode, Query, Result, Results};

#[async_trait]
pub trait Store: Send + Sync {
    async fn health(&self) -> Result<()>;
    async fn counts(&self) -> Result<(i64, i64, i64)>;
    async fn claim(&self, client: Uuid, input: Claim) -> Result<Option<Item>>;
    async fn complete(&self, client: Uuid, input: Complete) -> Result<()>;
    async fn forget(&self, client: Uuid, input: Forget) -> Result<()>;
    async fn reset(&self, client: Uuid) -> Result<()>;
    async fn query(&self, client: Uuid, input: Query) -> Result<Results>;
}

pub struct Postgres(PgPool);

fn unavailable(_: sqlx::Error) -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

impl Postgres {
    pub async fn migrate(pool: PgPool) -> std::result::Result<Self, &'static str> {
        sqlx::migrate!()
            .run(&pool)
            .await
            .map_err(|_| "database migration failed")?;
        Ok(Self(pool))
    }

    // Serialize snapshot changes even when this client's catalog starts empty.
    async fn snapshot(&self, client: Uuid) -> Result<Transaction<'_, Pg>> {
        let mut tx = self.0.begin().await.map_err(unavailable)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 0))")
            .bind(client)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        Ok(tx)
    }
}

#[async_trait]
impl Store for Postgres {
    async fn health(&self) -> Result<()> {
        sqlx::query("SELECT shape FROM search_files LIMIT 0")
            .execute(&self.0)
            .await
            .map_err(unavailable)?;
        Ok(())
    }

    async fn counts(&self) -> Result<(i64, i64, i64)> {
        sqlx::query_as("SELECT count(*), count(sha256), count(shape) FROM search_files")
            .fetch_one(&self.0)
            .await
            .map_err(unavailable)
    }

    async fn claim(&self, client: Uuid, input: Claim) -> Result<Option<Item>> {
        let mut tx = self.snapshot(client).await?;
        sqlx::query(
            "DELETE FROM search_files f WHERE f.client_id = $1 AND NOT EXISTS (
                SELECT 1 FROM jsonb_to_recordset($2) AS s(id uuid, version uuid, step bool)
                WHERE (s.id, s.version, s.step) = (f.id, f.version, f.step)
             )",
        )
        .bind(client)
        .bind(Json(&input.files))
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO search_files (client_id, id, version, step)
             SELECT $1, id, version, step FROM jsonb_to_recordset($2) AS s(id uuid, version uuid, step bool)
             ON CONFLICT (client_id, id) DO NOTHING"
        ).bind(client).bind(Json(&input.files)).execute(&mut *tx).await.map_err(unavailable)?;

        // FIFO by due time within the hash/poll queue. A retry rejoins behind
        // already waiting work. CAD-only submissions have lower priority.
        let item = sqlx::query_as(
            "WITH candidate AS (
                SELECT id FROM search_files
                WHERE client_id = $1 AND NOT terminal AND retry_at <= now()
                  AND (lease_until IS NULL OR lease_until <= now())
                  AND (sha256 IS NULL OR ($2 AND step AND shape IS NULL))
                ORDER BY (job_id IS NULL AND sha256 IS NOT NULL), retry_at, (job_id IS NULL), id
                LIMIT 1 FOR UPDATE SKIP LOCKED
             )
             UPDATE search_files f SET lease = $3, lease_until = clock_timestamp() + interval '180 seconds',
                    claimed_cad = $2 AND step AND shape IS NULL
             FROM candidate c WHERE f.client_id = $1 AND f.id = c.id
             RETURNING f.id, version, lease, sha256 IS NULL AS need_hash, claimed_cad AS need_cad, job_id"
        ).bind(client).bind(input.cad).bind(Uuid::new_v4()).fetch_optional(&mut *tx).await.map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        Ok(item)
    }

    async fn complete(&self, client: Uuid, input: Complete) -> Result<()> {
        let fp = input.fingerprint.as_ref();
        let updated = sqlx::query(
            "UPDATE search_files SET
                sha256 = coalesce($5, sha256), job_id = $6,
                shape = coalesce($7::real[]::vector, shape),
                scale = coalesce($8, scale), holes = coalesce($9, holes),
                terminal = $10 = -1, retry_at = now() + make_interval(secs => $10::int),
                lease = NULL, lease_until = NULL, claimed_cad = false
             WHERE client_id = $1 AND id = $2 AND version = $3 AND lease = $4
               AND lease_until > clock_timestamp()
               AND (sha256 IS NULL OR $5 IS NULL OR $5 = sha256)
               AND ($10 <> 0 OR sha256 IS NOT NULL OR $5 IS NOT NULL)
               AND (claimed_cad OR ($6 IS NULL AND $7 IS NULL))",
        )
        .bind(client)
        .bind(input.id)
        .bind(input.version)
        .bind(input.lease)
        .bind(input.sha256)
        .bind(input.job_id)
        .bind(fp.map(|v| v.shape.as_slice()))
        .bind(fp.map(|v| v.scale))
        .bind(fp.map(|v| v.holes))
        .bind(input.retry_seconds)
        .execute(&self.0)
        .await
        .map_err(unavailable)?;
        if updated.rows_affected() == 0 {
            return Err(StatusCode::CONFLICT);
        }
        Ok(())
    }

    async fn forget(&self, client: Uuid, input: Forget) -> Result<()> {
        let mut tx = self.snapshot(client).await?;
        sqlx::query("DELETE FROM search_files WHERE client_id = $1 AND id = $2 AND version = $3")
            .bind(client)
            .bind(input.id)
            .bind(input.version)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)
    }

    async fn reset(&self, client: Uuid) -> Result<()> {
        let mut tx = self.snapshot(client).await?;
        sqlx::query("DELETE FROM search_files WHERE client_id = $1")
            .bind(client)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)
    }

    async fn query(&self, client: Uuid, input: Query) -> Result<Results> {
        // Count and rank against the same MVCC snapshot. Carry source status
        // through the left join even when the result set is empty.
        let rows: Vec<Hit> = sqlx::query_as(include_str!("query.sql"))
            .bind(client)
            .bind(Json(&input.files))
            .bind(input.id)
            .bind(input.mode != Mode::Duplicates)
            .bind(input.mode == Mode::Size)
            .bind(i64::from(input.limit))
            .fetch_all(&self.0)
            .await
            .map_err(unavailable)?;
        let header = rows.first().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let status = if header.ready {
            "ready"
        } else if header.unavailable {
            "unavailable"
        } else {
            "indexing"
        };
        let indexed = header.indexed;
        let matches = rows
            .into_iter()
            .filter_map(|row| {
                let duplicate = row.duplicate?;
                Some(Match {
                    id: row.id?,
                    version: row.version?,
                    r#match: if duplicate { "duplicate" } else { "similar" },
                    score: row.score?,
                    scale: if duplicate { None } else { row.scale },
                    holes_delta: if duplicate { None } else { row.holes_delta },
                })
            })
            .collect();
        Ok(Results {
            status,
            indexed,
            matches,
        })
    }
}

#[derive(sqlx::FromRow)]
struct Hit {
    ready: bool,
    unavailable: bool,
    indexed: i64,
    id: Option<Uuid>,
    version: Option<Uuid>,
    duplicate: Option<bool>,
    score: Option<f64>,
    scale: Option<f64>,
    holes_delta: Option<i32>,
}
