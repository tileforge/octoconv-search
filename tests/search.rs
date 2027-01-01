use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const TOKEN: &str = "test-token";

struct Fixture {
    app: Router,
    pool: PgPool,
    client: Uuid,
}

impl Fixture {
    async fn new() -> Self {
        let db = std::env::var("DATABASE_URL")
            .expect("set DATABASE_URL to a disposable pgvector database");
        let pool = PgPool::connect(&db).await.unwrap();
        let app = octoconv_search::app(pool.clone(), TOKEN).await.unwrap();
        Self {
            app,
            pool,
            client: Uuid::new_v4(),
        }
    }

    async fn send(&self, path: &str, token: &str, body: Option<String>) -> (StatusCode, String) {
        let mut request = Request::builder()
            .uri(path)
            .method(if body.is_some() { "POST" } else { "GET" })
            .header("Content-Type", "application/json");
        if !token.is_empty() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = self
            .app
            .clone()
            .oneshot(request.body(Body::from(body.unwrap_or_default())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 256 * 1024).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn path(&self, action: &str) -> String {
        format!("/v1/clients/{}/{action}", self.client)
    }

    async fn post(&self, action: &str, data: Value, expected: u16) -> Value {
        let (status, body) = self
            .send(&self.path(action), TOKEN, Some(data.to_string()))
            .await;
        assert_eq!(status, expected, "{action} {body}");
        if status == 200 {
            serde_json::from_str(&body).unwrap()
        } else {
            Value::Null
        }
    }

    async fn claim(&self, files: &[Value], cad: bool) -> Value {
        self.post("claim", json!({"files":files,"cad":cad}), 200)
            .await["item"]
            .take()
    }

    async fn query(&self, files: &[Value], mode: &str, limit: u8) -> Value {
        self.post("query", query(files, mode, limit), 200).await
    }

    async fn index(&self, files: &[Value], entries: &[(&str, Option<Value>)]) {
        for _ in entries {
            let item = self.claim(files, true).await;
            let i = files
                .iter()
                .position(|f| f["id"] == item["id"])
                .expect("missing claim");
            let (sha, fp) = &entries[i];
            let mut input = complete(&item, 0);
            input["sha256"] = json!(sha.repeat(64));
            if let Some(fp) = fp {
                input["fingerprint"] = fp.clone();
            }
            self.post("complete", input, 204).await;
        }
    }

    async fn due(&self) {
        sqlx::query("UPDATE search_files SET retry_at = now() WHERE client_id = $1")
            .bind(self.client)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

fn file(index: u128, step: bool) -> Value {
    json!({"id":Uuid::from_u128(index),"version":Uuid::new_v4(),"step":step})
}

fn query(files: &[Value], mode: &str, limit: u8) -> Value {
    json!({"id":files[0]["id"],"version":files[0]["version"],"mode":mode,"limit":limit,"files":files})
}

fn complete(item: &Value, retry: i32) -> Value {
    json!({"id":item["id"],"version":item["version"],"lease":item["lease"],"retry_seconds":retry})
}

fn part(scale: f64) -> Value {
    json!({
        "schema_version":1,"volume_mm3":12000.0*scale.powi(3),"area_mm2":6400.0*scale.powi(2),
        "solids":1,"moments_mm2":[50.0*scale.powi(2),100.0*scale.powi(2),120.0*scale.powi(2)],
        "holes":[{"diameter_mm":3.0*scale,"depth_mm":9.0*scale,"offset_mm":14.0*scale},
                 {"diameter_mm":4.0*scale,"depth_mm":6.0*scale,"offset_mm":0.0}]
    })
}

#[tokio::test]
async fn exact_copies_follow_client_visibility_and_current_version() {
    let mut db = Fixture::new().await;
    let mut files = vec![file(1, false), file(2, false), file(3, false)];
    assert_eq!(
        db.query(&files, "duplicates", 1).await["status"],
        "indexing"
    );
    db.index(&files, &[("a", None), ("a", None), ("b", None)])
        .await;
    let result = db.query(&files, "duplicates", 20).await;
    assert_eq!(
        result,
        json!({"status":"ready","indexed":3,"matches":[{
            "id":files[1]["id"],"version":files[1]["version"],"match":"duplicate","score":1.0
        }]})
    );
    assert!(
        db.query(&files[0..1], "duplicates", 20).await["matches"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let first = db.client;
    db.client = Uuid::new_v4();
    db.index(&files, &[("a", None), ("b", None), ("a", None)])
        .await;
    assert_eq!(
        db.query(&files, "duplicates", 1).await["matches"][0]["id"],
        files[2]["id"]
    );
    db.post("reset", json!({}), 204).await;
    db.client = first;
    assert_eq!(db.query(&files, "duplicates", 20).await, result);

    let old = files[1].clone();
    files[1]["version"] = json!(Uuid::new_v4());
    assert_eq!(
        db.query(&files, "duplicates", 1).await,
        json!({"status":"ready","indexed":2,"matches":[]})
    );
    let replaced = db.claim(&files, false).await;
    assert_eq!(replaced["version"], files[1]["version"]);
    db.post(
        "forget",
        json!({"id":old["id"],"version":old["version"]}),
        204,
    )
    .await;
    let mut write = complete(&replaced, 0);
    write["sha256"] = json!("a".repeat(64));
    db.post("complete", write, 204).await;
    assert_eq!(db.query(&files, "duplicates", 20).await["indexed"], 3);
    for _ in 0..2 {
        db.post(
            "forget",
            json!({"id":files[1]["id"],"version":files[1]["version"]}),
            204,
        )
        .await;
    }
    assert_eq!(db.query(&files, "duplicates", 1).await["indexed"], 2);
    assert!(db.claim(&[], false).await.is_null());
    assert_eq!(db.query(&files, "duplicates", 1).await["indexed"], 0);
}

#[tokio::test]
async fn geometry_orders_duplicates_first_then_exact_visible_distances() {
    let db = Fixture::new().await;
    let files = (1..=6).map(|i| file(i, true)).collect::<Vec<_>>();
    let mut rotated = part(1.);
    rotated["holes"].as_array_mut().unwrap().reverse();
    let mut drilled = part(1.);
    drilled["holes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"diameter_mm":2.0,"depth_mm":10.0,"offset_mm":11.0}));
    db.index(
        &files,
        &[
            ("a", Some(part(1.))),
            ("b", Some(part(2.))),
            ("c", Some(rotated)),
            ("d", Some(drilled)),
            ("a", Some(part(1.))),
            ("e", Some(part(1.))),
        ],
    )
    .await;
    let shape = db.query(&files, "shape", 20).await;
    assert_eq!(shape["indexed"], 6);
    let hits = shape["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 5);
    assert_eq!(hits[0]["match"], "duplicate");
    assert_eq!(hits[0]["id"], files[4]["id"]);
    for (i, original) in [(1, 1), (2, 2), (3, 5)] {
        assert_eq!(hits[i]["id"], files[original]["id"]);
        assert_eq!(hits[i]["match"], "similar");
        assert_eq!(hits[i]["score"], 1.0);
        assert_eq!(hits[i]["holes_delta"], 0);
    }
    assert_eq!(hits[1]["scale"], 2.0);
    assert_eq!(hits[4]["holes_delta"], 1);
    assert!(hits[4]["score"].as_f64().unwrap() < 1.0);
    let size = db.query(&files, "size", 20).await;
    assert_eq!(size["matches"][1]["id"], files[2]["id"]);
    let scaled = size["matches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == files[1]["id"])
        .unwrap();
    assert!(scaled["score"].as_f64().unwrap() < 1.0);
    let small = db
        .query(&[files[0].clone(), files[3].clone()], "shape", 1)
        .await;
    assert_eq!(small["matches"], json!([hits[4]]));
    assert_eq!(small["indexed"], 2);
    assert_eq!(
        db.query(&files, "duplicates", 20).await["matches"],
        json!([hits[0]])
    );
}

#[tokio::test]
async fn invalid_snapshots_are_rejected_before_reconciliation() {
    let db = Fixture::new().await;
    let files = [file(1, false)];
    db.index(&files, &[("b", None)]).await;
    let path = db.path("claim");
    for token in ["", "bad"] {
        assert_eq!(
            db.send(&path, token, Some(r#"{"files":[],"cad":false}"#.into()))
                .await
                .0,
            401
        );
    }
    for body in [
        r#"{"files":[],"cad":false"#,
        r#"{"files":[],"cad":false,"cad":false}"#,
        r#"{"files":[],"cad":false,"next":"page"}"#,
        r#"{"files":null,"cad":false}"#,
        r#"[[],false]"#,
        r#"{"cad":false}"#,
        r#"{"files":[{}],"cad":false}"#,
    ] {
        assert!(
            db.send(&path, TOKEN, Some(body.into()))
                .await
                .0
                .is_client_error()
        );
    }
    assert_eq!(
        db.send(&path, TOKEN, Some(" ".repeat(256 * 1024 + 1)))
            .await
            .0,
        413
    );
    db.post(
        "claim",
        json!({"files":[files[0],file(1,true)],"cad":false}),
        400,
    )
    .await;
    let catalog = (1..=1001).map(|n| file(n, true)).collect::<Vec<_>>();
    db.post("claim", json!({"files":catalog,"cad":true}), 400)
        .await;
    for limit in [0, 21] {
        db.post("query", query(&files, "duplicates", limit), 400)
            .await;
    }
    db.post("query", query(&files, "bad", 1), 400).await;
    db.post("reset", json!({"client":db.client}), 400).await;
    assert_eq!(db.query(&files, "duplicates", 1).await["indexed"], 1);
    assert!(!db.claim(&catalog[..1000], false).await.is_null());
}

#[tokio::test]
async fn malformed_fingerprints_never_consume_the_lease() {
    let db = Fixture::new().await;
    let files = [file(1, true)];
    let item = db.claim(&files, true).await;
    let mut payload = complete(&item, 0);
    payload["sha256"] = json!("b".repeat(64));
    payload["fingerprint"] = part(1.);
    for (field, value) in [
        ("volume_mm3", json!(0.)),
        ("area_mm2", json!(1e21)),
        ("schema_version", json!(2)),
        ("solids", json!(10001)),
        ("holes", json!(vec![part(1.)["holes"][0].clone(); 257])),
        (
            "holes",
            json!([{"diameter_mm":1,"depth_mm":1,"offset_mm":-1}]),
        ),
        ("moments_mm2", json!([1, 3, 2])),
        ("moments_mm2", json!([1, 2])),
        ("moments_mm2", json!([0, 1, 2])),
        ("filename", json!("name")),
    ] {
        let mut invalid = payload.clone();
        invalid["fingerprint"][field] = value;
        db.post("complete", invalid, 400).await;
    }
    let padded = payload.to_string().replace(
        "\"area_mm2\":",
        &format!("\"area_mm2\":{}", " ".repeat(65536)),
    );
    assert_eq!(
        db.send(&db.path("complete"), TOKEN, Some(padded)).await.0,
        400
    );
    let mut invalid = payload.clone();
    invalid["sha256"] = json!("A".repeat(64));
    db.post("complete", invalid, 400).await;
    db.post("complete", payload.clone(), 204).await;
    db.post("complete", payload, 409).await;
}

#[tokio::test]
async fn leases_expire_and_reject_stale_or_cross_client_writes() {
    let mut db = Fixture::new().await;
    let files = [file(1, true)];
    let (a, b) = tokio::join!(db.claim(&files, false), db.claim(&files, false));
    assert_ne!(a.is_null(), b.is_null());
    let item = if a.is_null() { b } else { a };
    assert_eq!(item["need_hash"], true);
    assert_eq!(item["need_cad"], false);
    let mut stale = complete(&item, 0);
    stale["sha256"] = json!("a".repeat(64));
    let client = db.client;
    db.client = Uuid::new_v4();
    db.post("complete", stale.clone(), 409).await;
    db.client = client;
    let remaining: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM lease_until - now())::float8 FROM search_files WHERE client_id = $1"
    ).bind(db.client).fetch_one(&db.pool).await.unwrap();
    assert!((150.0..=180.0).contains(&remaining));
    sqlx::query("UPDATE search_files SET lease_until = now() WHERE client_id = $1")
        .bind(db.client)
        .execute(&db.pool)
        .await
        .unwrap();
    db.post("complete", stale.clone(), 409).await;
    let item2 = db.claim(&files, false).await;
    assert_ne!(item2["lease"], item["lease"]);
    db.post("complete", stale.clone(), 409).await;
    stale["lease"] = item2["lease"].clone();
    for _ in 0..2 {
        db.post("reset", json!({}), 204).await;
    }
    db.post("complete", stale, 409).await;
    let item3 = db.claim(&files, true).await;
    let revised = [file(1, true)];
    assert_eq!(
        db.claim(&revised, true).await["version"],
        revised[0]["version"]
    );
    db.post("complete", complete(&item3, -1), 409).await;
}

#[tokio::test]
async fn poll_and_retry_preserve_hash_and_leave_room_for_new_work() {
    let db = Fixture::new().await;
    let files = [file(1, true), file(2, true)];
    let item = db.claim(&files[..1], true).await;
    let job = Uuid::new_v4();
    let mut pending = complete(&item, 2);
    pending["sha256"] = json!("a".repeat(64));
    pending["job_id"] = json!(job);
    db.post("complete", pending, 204).await;
    assert_eq!(db.query(&files, "shape", 1).await["status"], "indexing");
    assert_eq!(db.query(&files, "duplicates", 1).await["status"], "ready");
    db.due().await;
    assert!(db.claim(&files[..1], false).await.is_null());
    let poll = db.claim(&files, true).await;
    assert_eq!(poll["job_id"], json!(job));
    assert_eq!(poll["need_hash"], false);
    assert_eq!(poll["need_cad"], true);
    let mut retry = complete(&poll, 30);
    retry["job_id"] = json!(job);
    db.post("complete", retry, 204).await;
    let new = db.claim(&files, true).await;
    assert_eq!(new["id"], files[1]["id"]);
    let mut unsupported = complete(&new, -1);
    unsupported["sha256"] = json!("a".repeat(64));
    db.post("complete", unsupported, 204).await;
    assert!(db.claim(&files, true).await.is_null());
    db.due().await;
    let poll = db.claim(&files, true).await;
    assert_eq!(poll["job_id"], json!(job));
    let mut success = complete(&poll, 0);
    success["fingerprint"] = part(1.);
    db.post("complete", success, 204).await;
    assert!(db.claim(&files, true).await.is_null());
    let result = db.query(&files, "shape", 1).await;
    assert_eq!(result["indexed"], 1);
    assert_eq!(result["status"], "ready");
    assert_eq!(result["matches"][0]["match"], "duplicate");
    let reversed = [files[1].clone(), files[0].clone()];
    assert_eq!(
        db.query(&reversed, "size", 1).await["status"],
        "unavailable"
    );
    assert_eq!(db.query(&reversed, "duplicates", 1).await["indexed"], 2);
    db.post("reset", json!({}), 204).await;
    assert_eq!(db.claim(&reversed[..1], true).await["need_cad"], true);
}

#[tokio::test]
async fn health_checks_storage_and_metrics_require_a_bearer() {
    let db = Fixture::new().await;
    assert_eq!(db.send("/healthz", "", None).await.0, 200);
    assert_eq!(db.send("/metrics", "", None).await.0, 401);
    assert_eq!(db.send("/metrics", "bad", None).await.0, 401);
    let (status, body) = db.send("/metrics", TOKEN, None).await;
    assert_eq!(status, 200);
    assert!(body.contains("octoconv_search_files "));
    assert!(!body.contains(&db.client.to_string()));
    db.pool.close().await;
    assert_eq!(db.send("/healthz", "", None).await.0, 503);
    assert_eq!(db.send("/metrics", TOKEN, None).await.0, 503);
}

#[tokio::test]
async fn hash_only_catalog_can_enable_cad_later_and_honors_limits() {
    let db = Fixture::new().await;
    let files = (1..=22).map(|n| file(n, true)).collect::<Vec<_>>();
    for _ in &files {
        let item = db.claim(&files, false).await;
        assert_eq!(item["need_cad"], false);
        let mut success = complete(&item, 0);
        success["sha256"] = json!("f".repeat(64));
        db.post("complete", success, 204).await;
    }
    assert!(db.claim(&files, false).await.is_null());
    for limit in [1, 20] {
        let result = db.query(&files, "duplicates", limit).await;
        assert_eq!(result["indexed"], 22);
        let hits = result["matches"].as_array().unwrap();
        assert_eq!(hits.len(), usize::from(limit));
        assert_eq!(hits.last().unwrap()["id"], files[usize::from(limit)]["id"]);
    }
    let cad = db.claim(&files, true).await;
    assert_eq!(cad["need_hash"], false);
    assert_eq!(cad["need_cad"], true);
}

#[tokio::test]
async fn extreme_finite_measurements_yield_finite_results() {
    let db = Fixture::new().await;
    let files = [file(1, true), file(2, true)];
    let mut small = part(1.);
    small["volume_mm3"] = json!(1e-300);
    small["moments_mm2"] = json!([1e-300, 1e-300, 1e-300]);
    let mut large = part(1.);
    large["volume_mm3"] = json!(1e30);
    large["area_mm2"] = json!(1e20);
    large["moments_mm2"] = json!([1e20, 1e20, 1e20]);
    db.index(&files, &[("c", Some(small)), ("d", Some(large))])
        .await;
    let result = db.query(&files, "size", 1).await;
    let other = &result["matches"][0];
    assert!(other["scale"].as_f64().unwrap().is_finite());
    assert!((0.0..1.0).contains(&other["score"].as_f64().unwrap()));
}
