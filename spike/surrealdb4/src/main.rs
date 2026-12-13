//! Throwaway SDK 4.1 probes for the SurrealDB 4 spike. CI only, never merged.
//! Each probe prints one Markdown line per finding and never panics on a
//! failed probe: the point is the record, not a red build.
use std::{env, process::Command, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::json;
use surrealdb::{
    engine::remote::ws::{Client, Ws},
    opt::auth::{Database, Root},
    types::{RecordId, SerdeWrapper, SurrealValue, Value},
    Surreal,
};
use time::OffsetDateTime;

type Db = Surreal<Client>;
type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn arg(i: usize) -> String {
    env::args().nth(i).unwrap_or_default()
}

async fn root(endpoint: &str, ns: &str, database: &str) -> Res<Db> {
    let db = Surreal::new::<Ws>(endpoint).await?;
    db.signin(Root {
        username: "root".into(),
        password: "root".into(),
    })
    .await?;
    db.query(format!(
        "DEFINE NAMESPACE IF NOT EXISTS {ns}; USE NS {ns}; DEFINE DATABASE IF NOT EXISTS {database};"
    ))
    .await?
    .check()?;
    db.use_ns(ns).use_db(database).await?;
    Ok(db)
}

fn line(name: &str, result: Res<String>) {
    match result {
        Ok(detail) => println!("- {name}: OK — {detail}"),
        Err(error) => println!("- {name}: FAILED — {error}"),
    }
}

/// The candidate store-helper bridge: serde bindings go through
/// `SerdeWrapper`, then every top-level NULL becomes NONE, because Core's
/// `json!` bindings use JSON null for "absent" and `option<T>` rejects NULL.
fn bind<T: Serialize + for<'de> Deserialize<'de> + 'static>(bindings: T) -> Value {
    match SerdeWrapper(bindings).into_value() {
        Value::Object(mut object) => {
            for value in object.values_mut() {
                if matches!(value, Value::Null) {
                    *value = Value::None;
                }
            }
            Value::Object(object)
        }
        other => other,
    }
}

/// Rows come back as a surreal `Value` and go through serde, so Core's
/// existing row structs keep their serde attributes.
async fn rows<T: for<'de> Deserialize<'de>>(db: &Db, query: &str, bindings: Value) -> Res<Vec<T>> {
    let mut request = db.query(query);
    // Binding `Value::None` is refused ("Invalid variables type"): only
    // objects are variables.
    if !matches!(bindings, Value::None) {
        request = request.bind(bindings);
    }
    let value: Value = request.await?.check()?.take(0)?;
    Ok(Vec::<T>::deserialize(value)?)
}

#[derive(Serialize, Deserialize)]
struct Typed {
    id: String,
    #[serde(with = "time::serde::rfc3339")]
    dt: OffsetDateTime,
    #[serde(with = "serde_bytes")]
    b: Vec<u8>,
    d: rust_decimal::Decimal,
    s: Option<String>,
    r: RecordId,
}

/// The shape of `crates/identity` bindings: flattened JSON plus typed
/// fields.
#[derive(Serialize, Deserialize)]
struct Flattened {
    #[serde(flatten)]
    fields: serde_json::Value,
    #[serde(with = "serde_bytes")]
    b: Vec<u8>,
    r: RecordId,
}

#[derive(Deserialize, Debug)]
struct Row {
    id: String,
    #[serde(with = "time::serde::rfc3339")]
    dt: OffsetDateTime,
    #[serde(with = "serde_bytes")]
    b: Vec<u8>,
    d: rust_decimal::Decimal,
    ds: String,
    s: Option<String>,
    r: Option<String>,
}

const BYTES: [u8; 6] = [0, 1, 127, 128, 254, 255];
const DECIMAL: &str = "12345678901234.123456789012";

async fn bridge(endpoint: &str) -> Res<()> {
    let db = root(endpoint, "spike_bridge", "core").await?;
    db.query(
        "DEFINE TABLE t SCHEMAFULL;
         DEFINE FIELD id ON t TYPE string;
         DEFINE FIELD dt ON t TYPE datetime;
         DEFINE FIELD b ON t TYPE bytes;
         DEFINE FIELD d ON t TYPE decimal;
         DEFINE FIELD ds ON t TYPE string;
         DEFINE FIELD s ON t TYPE option<string>;
         DEFINE FIELD r ON t TYPE option<record<t>>;",
    )
    .await?
    .check()?;
    let dt = OffsetDateTime::parse(
        "2026-10-05T12:34:56.123456789Z",
        &time::format_description::well_known::Rfc3339,
    )?;
    let decimal: rust_decimal::Decimal = DECIMAL.parse()?;
    let typed = |id: &str| Typed {
        id: id.into(),
        dt,
        b: BYTES.to_vec(),
        d: decimal,
        s: None,
        r: RecordId::new("t", "a"),
    };
    let create = "CREATE t SET id = $id, dt = <datetime>$dt, b = $b, d = <decimal>$d, ds = <string>$d, s = $s, r = $r RETURN NONE";

    line("serde struct via SerdeWrapper (datetime cast, bytes, decimal, Option None, RecordId)", async {
        db.query(create).bind(bind(typed("a"))).await?.check()?;
        Ok("created".into())
    }.await);

    line("datetime string into TYPE datetime without `<datetime>` cast", async {
        db.query("CREATE t SET id = $id, dt = $dt, b = $b, d = <decimal>$d, ds = '', s = $s RETURN NONE")
            .bind(bind(typed("nocast"))).await?.check()?;
        Ok("accepted (string coerced)".into())
    }.await);

    line("json! null bound as-is into option<string>", async {
        db.query("CREATE t SET id = 'null', dt = time::now(), b = <bytes>'', d = 1dec, ds = '', s = $s RETURN NONE")
            .bind(json!({"s": null})).await?.check()?;
        Ok("accepted".into())
    }.await);

    line("json! null mapped to NONE by the helper", async {
        db.query("CREATE t SET id = 'none', dt = time::now(), b = <bytes>'', d = 1dec, ds = '', s = $s RETURN NONE")
            .bind(bind(json!({"s": null}))).await?.check()?;
        Ok("accepted".into())
    }.await);

    line("flattened json! + serde_bytes + RecordId (identity binding shape)", async {
        let value = bind(Flattened {
            fields: json!({"id": "flat", "s": null, "dt": "2026-10-05T12:34:56Z", "d": DECIMAL}),
            b: BYTES.to_vec(),
            r: RecordId::new("t", "a"),
        });
        db.query(create).bind(value).await?.check()?;
        Ok("created".into())
    }.await);

    line("bytes as a serde_json array (serde_json::to_value route) with `<bytes>` cast", async {
        let b = serde_json::to_value(serde_bytes::Bytes::new(&BYTES))?;
        db.query("CREATE t SET id = 'jsonbytes', dt = time::now(), b = <bytes>$b, d = 1dec, ds = '' RETURN NONE")
            .bind(json!({"b": b})).await?.check()?;
        Ok(format!("accepted from {b}"))
    }.await);

    line("raw row shape (Value::into_json_value)", async {
        let value: Value = db
            .query("SELECT * FROM t WHERE record::id(id) = 'a'")
            .await?
            .check()?
            .take(0)?;
        Ok(format!("`{}`", value.into_json_value()))
    }.await);

    line("take into serde row struct (datetime, bytes, decimal, NONE, record id as text)", async {
        let found: Vec<Row> = rows(
            &db,
            "SELECT record::id(id) AS id, dt, b, d, ds, s, <string>r AS r FROM t WHERE record::id(id) IN ['a', 'flat'] ORDER BY id",
            Value::None,
        )
        .await?;
        let ok = found.len() == 2
            && found.iter().all(|row| {
                row.dt == dt && row.b == BYTES && row.d == decimal && row.ds == DECIMAL && row.s.is_none()
            });
        if !ok {
            return Err(format!("mismatch: {found:?}").into());
        }
        Ok(format!("exact round trip, e.g. {:?}", found[0]))
    }.await);

    line("take into serde row struct via Value::into_json_value + serde_json::from_value", async {
        let value: Value = db
            .query("SELECT record::id(id) AS id, dt, b, d, ds, s, <string>r AS r FROM t WHERE record::id(id) IN ['a', 'flat'] ORDER BY id")
            .await?
            .check()?
            .take(0)?;
        let found: Vec<Row> = serde_json::from_value(value.into_json_value())?;
        // 'flat' was written with whole seconds.
        let flat_dt = OffsetDateTime::parse("2026-10-05T12:34:56Z", &time::format_description::well_known::Rfc3339)?;
        let ok = found.len() == 2
            && found.iter().all(|row| {
                row.dt == if row.id == "a" { dt } else { flat_dt }
                    && row.b == BYTES && row.d == decimal && row.ds == DECIMAL && row.s.is_none()
                    && row.r.as_deref() == Some("t:a")
            });
        if !ok {
            return Err(format!("mismatch: {found:?}").into());
        }
        Ok(format!("exact round trip, e.g. {:?}", found[0]))
    }.await);

    line("record id taken directly through serde", async {
        let value: Value = db.query("SELECT VALUE id FROM t WHERE record::id(id) = 'a'").await?.check()?.take(0)?;
        let json = serde_json::Value::deserialize(value.clone())?;
        let typed = Vec::<RecordId>::from_value(value)?;
        Ok(format!("serde_json sees `{json}`; SurrealValue gives `{typed:?}`"))
    }.await);

    line("decimal stored as decimal, taken into f64", async {
        let found: Vec<f64> = rows(&db, "SELECT VALUE d FROM t WHERE record::id(id) = 'a'", Value::None).await?;
        Ok(format!("{found:?}"))
    }.await);

    line("NONE vs NULL read back", async {
        let value: Value = db
            .query("SELECT record::id(id) AS id, s, s IS NONE AS is_none FROM t WHERE record::id(id) IN ['null', 'none', 'a'] ORDER BY id")
            .await?
            .check()?
            .take(0)?;
        Ok(format!("`{}`", value.into_json_value()))
    }.await);

    line("binding Value::None directly", async {
        db.query("RETURN 1").bind(Value::None).await?.check()?;
        Ok("accepted".into())
    }.await);

    line("query helper error shape for an unknown table (no rows vs error)", async {
        let found: Vec<serde_json::Value> = rows(&db, "SELECT * FROM missing_table", Value::None).await?;
        Ok(format!("{found:?}"))
    }.await);
    Ok(())
}

async fn editor(endpoint: &str, ns: &str, database: &str, user: &str, pass: &str) -> Res<()> {
    let signin = |password: String| async move {
        let db = Surreal::new::<Ws>(endpoint).await?;
        db.signin(Database {
            namespace: ns.into(),
            database: database.into(),
            username: user.into(),
            password,
        })
        .await?;
        db.use_ns(ns).use_db(database).await?;
        Res::<Db>::Ok(db)
    };
    line("SDK 4.1 sign-in as the migrated database EDITOR", async {
        let db = signin(pass.into()).await?;
        let version: Option<i64> = db
            .query("SELECT VALUE version FROM ONLY schema_version:baseline")
            .await?
            .check()?
            .take(0)?;
        let users: Vec<String> = rows(&db, "SELECT VALUE record::id(id) FROM users", Value::None).await?;
        db.query("CREATE users SET id = 'editor-write', display_name = 'x', status = 'active', created_at = time::now(), updated_at = time::now() RETURN NONE")
            .await?
            .check()?;
        Ok(format!("schema_version {version:?}, users {users:?}, EDITOR write ok"))
    }.await);
    line("SDK 4.1 sign-in with a wrong password is refused", async {
        match signin("wrong".into()).await {
            Ok(_) => Err("accepted a wrong password".into()),
            Err(error) => Ok(format!("refused: {error}")),
        }
    }.await);
    Ok(())
}

async fn idle(endpoint: &str, seconds: u64) -> Res<()> {
    let db = root(endpoint, "spike_idle", "core").await?;
    db.query("RETURN 1").await?.check()?;
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    line(&format!("query on one connection after {seconds}s idle"), async {
        let n: Option<i64> = db.query("RETURN 2").await?.check()?.take(0)?;
        Ok(format!("returned {n:?}"))
    }.await);
    Ok(())
}

async fn reconnect(endpoint: &str, container: &str) -> Res<()> {
    let db = root(endpoint, "spike_reconnect", "core").await?;
    db.query("CREATE marker:one SET at = time::now() RETURN NONE").await?.check()?;
    let status = Command::new("docker").args(["restart", container]).status()?;
    println!("- `docker restart {container}`: {status}");
    let started = std::time::Instant::now();
    let mut last = String::new();
    for _ in 0..60 {
        match db.query("SELECT VALUE record::id(id) FROM marker").await.and_then(|r| r.check()) {
            Ok(mut response) => {
                let ids: Vec<String> = response.take(0)?;
                println!(
                    "- same client after server restart: OK — recovered in {:?}, session (auth, ns/db) replayed, read {ids:?}",
                    started.elapsed()
                );
                return Ok(());
            }
            Err(error) => last = error.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("- same client after server restart: FAILED — {last}");
    Ok(())
}

#[tokio::main]
async fn main() -> Res<()> {
    let endpoint = arg(2);
    match arg(1).as_str() {
        "bridge" => bridge(&endpoint).await,
        "editor" => editor(&endpoint, &arg(3), &arg(4), &arg(5), &arg(6)).await,
        "idle" => idle(&endpoint, arg(3).parse()?).await,
        "reconnect" => reconnect(&endpoint, &arg(3)).await,
        other => Err(format!("unknown probe {other}").into()),
    }
}
