//! A request whose row the database refuses fails; `/readyz` answers on the
//! connection production uses.
use super::*;

async fn scratch() -> Result<(jarvis_store::Database, String), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    let namespace = format!("unstored_{}", uuid::Uuid::now_v7().simple());
    jarvis_store::testing::use_scratch(&db, &namespace, "core").await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    Ok((db, namespace))
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_request_that_stored_nothing_fails() -> Result<(), Box<dyn std::error::Error>> {
    let (db, _) = scratch().await?;
    let root = env::temp_dir().join(format!("jarvis_unstored_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&root)?;
    let app = build_router(state(db.clone(), Some(Sandbox::new(&root)?)).await);
    let (token, _) = enroll_login(&app, &SigningKey::from_bytes(&rand::random())).await;
    db.query(
        "DEFINE FIELD OVERWRITE preview ON agent_pending_actions TYPE string ASSERT false; \
         DEFINE FIELD OVERWRITE objective ON coding_sessions TYPE string ASSERT false;",
    )
    .await?
    .check()?;
    for (uri, body) in [
        (
            "/v1/agent/action",
            json!({"type": "write_file", "path": "note.txt", "content": "text"}),
        ),
        (
            "/v1/coding/sessions",
            json!({"repository": "Example/Repo", "base_revision": "a".repeat(40),
                "objective": "Fix the parser"}),
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        let status = response.status();
        let answer = json_body(response).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {answer}");
        assert!(answer["error"].is_string(), "{uri}: {answer}");
        assert!(answer.get("pending_id").is_none(), "{uri}: {answer}");
        assert!(answer.get("session_id").is_none(), "{uri}: {answer}");
    }
    std::fs::remove_dir_all(&root)?;
    let mut stored = db
        .query(
            "SELECT VALUE record::id(id) FROM agent_pending_actions; \
             SELECT VALUE record::id(id) FROM coding_sessions; \
             SELECT VALUE outcome FROM agent_audit;",
        )
        .await?
        .check()?;
    for index in 0..3 {
        // No audit row says that an approval is pending either.
        assert_eq!(stored.take_serde::<Vec<String>>(index)?, [""; 0], "{index}");
    }
    Ok(())
}

/// The updater rolls a release back when `/readyz` is not ready, so a healthy
/// Core must answer it: connected as in production, by its own database
/// `EDITOR` user, also on every poll and next to other queries.
#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_healthy_core_is_ready() -> Result<(), Box<dyn std::error::Error>> {
    let (root, namespace) = scratch().await?;
    root.query("DEFINE USER core ON DATABASE PASSWORD 'fixture-password' ROLES EDITOR")
        .await?
        .check()?;
    let db = jarvis_store::connect(
        &env::var("JARVIS_SURREAL_TEST_ENDPOINT")?,
        &namespace,
        "core",
        "core",
        "fixture-password",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let app = build_router(state(db, None).await);
    let polls = (0..50).map(|_| {
        let app = app.clone();
        async move {
            let request = Request::builder().uri("/readyz").body(Body::empty());
            app.oneshot(request.unwrap()).await.unwrap().status()
        }
    });
    for status in futures_util::future::join_all(polls).await {
        assert_eq!(status, StatusCode::OK);
    }
    Ok(())
}
