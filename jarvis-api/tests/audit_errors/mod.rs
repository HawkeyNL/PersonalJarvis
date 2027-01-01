//! An audit row the database refuses is logged, and the action goes on.
use std::sync::Mutex;

use super::*;

/// The fields of every event logged on this thread.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<String>>>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0 += &format!(" {}={value:?}", field.name());
    }
}

impl tracing::Subscriber for Recorder {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(event.metadata().level().to_string());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
#[ignore = "requires JARVIS_SURREAL_TEST_* and a disposable SurrealDB server"]
async fn a_refused_audit_row_is_logged_and_the_action_goes_on(
) -> Result<(), Box<dyn std::error::Error>> {
    let db = Surreal::new::<Ws>(env::var("JARVIS_SURREAL_TEST_ENDPOINT")?).await?;
    db.signin(Root {
        username: env::var("JARVIS_SURREAL_TEST_USER")?,
        password: env::var("JARVIS_SURREAL_TEST_PASS")?,
    })
    .await?;
    jarvis_store::testing::use_scratch(
        &db,
        format!("audit_errors_{}", uuid::Uuid::now_v7().simple()),
        "test",
    )
    .await?;
    jarvis_store::apply_baseline_schema(&db).await?;
    let root = env::temp_dir().join(format!("jarvis_audit_errors_{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join("private-name.txt"), "private-text")?;
    let app = build_router(state(db.clone(), Some(Sandbox::new(&root)?)).await);
    let signing = SigningKey::from_bytes(&rand::random());
    let (token, _) = enroll_login(&app, &signing).await;
    db.query(
        "DELETE security_audit; DELETE agent_audit; \
         DEFINE FIELD OVERWRITE outcome ON security_audit TYPE string ASSERT false; \
         DEFINE FIELD OVERWRITE outcome ON agent_audit TYPE string ASSERT false;",
    )
    .await?
    .check()?;

    let recorder = Recorder::default();
    let _logging = tracing::subscriber::set_default(recorder.clone());
    // A parallel test may have cached these callsites as never enabled.
    tracing::callsite::rebuild_interest_cache();
    let post = |uri: &str, body: Value| {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let read = app
        .clone()
        .oneshot(post(
            "/v1/agent/action",
            json!({"type": "read_file", "path": "private-name.txt"}),
        ))
        .await?;
    assert_eq!(read.status(), StatusCode::OK);
    let login = app
        .clone()
        .oneshot(post(
            "/v1/auth/login",
            json!({
                "device_id": uuid::Uuid::now_v7(),
                "challenge_id": uuid::Uuid::now_v7(),
                "signature": "00".repeat(64),
            }),
        ))
        .await?;
    assert_eq!(login.status(), StatusCode::UNAUTHORIZED);
    std::fs::remove_dir_all(&root)?;

    let logged = recorder.0.lock().unwrap().clone();
    for (message, event) in [
        ("failed to write agent audit", "read_file"),
        ("failed to write security audit", "auth.login"),
    ] {
        assert!(
            logged.iter().any(|line| line.starts_with("WARN")
                && line.contains(message)
                && line.contains(event)),
            "{message}: {logged:?}"
        );
    }
    assert!(!logged.iter().any(|line| line.contains("private-")));
    let mut stored = db
        .query("SELECT VALUE event FROM security_audit; SELECT VALUE action_type FROM agent_audit")
        .await?
        .check()?;
    assert_eq!(stored.take_serde::<Vec<String>>(0)?, [""; 0]);
    assert_eq!(stored.take_serde::<Vec<String>>(1)?, [""; 0]);
    Ok(())
}
