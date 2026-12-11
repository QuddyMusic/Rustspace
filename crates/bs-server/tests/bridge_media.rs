//! Медиа личных мостов Telegram: прокси-раздача и миграция старых файлов.
//!
//! Сервер байты Telegram не хранит: `/api/uploads/` для ссылки из
//! `bs_bridge_media` отдаёт `503 bridge_media_unavailable`, пока аккаунт не
//! подключён (прокси из Telegram невозможен), а на неизвестное имя — 404.
//! Админ-миграция переносит файлы, которые мосты раньше скачивали на диск,
//! в `bs_bridge_media` и удаляет их с диска.

#![allow(clippy::expect_used, clippy::unwrap_used, reason = "тесты")]

use std::collections::HashMap;
use std::net::SocketAddr;

use bs_server::config::Config;
use bs_server::db::Db;
use bs_server::state::AppState;
use serde_json::{Value, json};

struct Server {
    base: String,
    http: reqwest::Client,
    state: AppState,
}

impl Server {
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self.http.request(method, format!("{}{path}", self.base));
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("запрос");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

async fn start() -> Server {
    let vars: HashMap<String, String> = [
        ("JWT_SECRET", "0123456789abcdef0123456789abcdef"),
        ("BS_PASSWORD_HASH_COST", "4"),
        ("DIRECTORY_ENDPOINT", ""),
        ("TRUSTED_PROXY_HOPS", "0"),
        ("DISABLE_RATE_LIMITS", "true"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let config = Config::from_map(&vars).expect("конфигурация");
    let state = AppState::new(config, Db::open_memory().expect("база")).expect("состояние");
    bs_server::bridges::spawn(&state);
    bs_server::bridges::personal::spawn(&state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("порт");
    let base = format!("http://{}", listener.local_addr().expect("адрес"));
    let app = bs_server::app(state.clone());
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("сервер");
    });
    Server {
        base,
        http: reqwest::Client::new(),
        state,
    }
}

async fn register(server: &Server, username: &str) -> (String, String) {
    let (status, me) = server
        .call(
            reqwest::Method::POST,
            "/api/auth/register",
            "",
            Some(json!({"username": username, "password": "password123"})),
        )
        .await;
    assert_eq!(status, 201);
    (
        me["token"].as_str().unwrap().to_owned(),
        me["user"]["id"].as_str().unwrap().to_owned(),
    )
}

/// Ссылка есть, но аккаунт Telegram не подключён: прокси не собрать.
#[tokio::test]
async fn telegram_proxy_unavailable_without_account() {
    let server = start().await;
    let (_, user) = register(&server, "quddy").await;
    let now = bs_server::state::now_ms();
    server
        .state
        .db
        .transaction(move |tx| {
            tx.execute(
                "INSERT INTO bs_personal_accounts \
                 (id, user_id, kind, remote_id, display, secret, state, created_at) \
                 VALUES ('acc1', ?, 'telegram', '1', 'tg', 'secret', 'pending', ?)",
                bs_server::params![&user, now],
            )?;
            tx.execute(
                "INSERT INTO bs_bridge_media \
                 (filename, account_id, remote_chat, remote_id, name, mimetype, size, created_at) \
                 VALUES ('tgm-42-abc123def456', 'acc1', '-100123', '42', 'clip.mp4', 'video/mp4', 1234, ?)",
                bs_server::params![now],
            )
        })
        .await
        .expect("посев");

    // Ссылка известна, живого аккаунта нет — 503.
    let (status, body) = server
        .call(
            reqwest::Method::GET,
            "/api/uploads/tgm-42-abc123def456",
            "",
            None,
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (503, Some("bridge_media_unavailable"))
    );

    // Никакой ссылки нет — 404, как у обычного отсутствующего файла.
    let (status, body) = server
        .call(reqwest::Method::GET, "/api/uploads/no-such-file", "", None)
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("file_not_found"))
    );
}

/// Аватарка мостового профиля: ссылка есть, аккаунт не подключён — 503.
#[tokio::test]
async fn telegram_photo_proxy_unavailable_without_account() {
    let server = start().await;
    let (_, user) = register(&server, "quddy").await;
    let now = bs_server::state::now_ms();
    server
        .state
        .db
        .transaction(move |tx| {
            tx.execute(
                "INSERT INTO bs_personal_accounts \
                 (id, user_id, kind, remote_id, display, secret, state, created_at) \
                 VALUES ('acc1', ?, 'telegram', '1', 'tg', 'secret', 'pending', ?)",
                bs_server::params![&user, now],
            )?;
            tx.execute(
                "INSERT INTO bs_bridge_photos \
                 (filename, account_id, remote_chat, photo_id, created_at) \
                 VALUES ('tgp-42-abc123def456', 'acc1', '-100123', '42', ?)",
                bs_server::params![now],
            )
        })
        .await
        .expect("посев");

    let (status, body) = server
        .call(
            reqwest::Method::GET,
            "/api/uploads/tgp-42-abc123def456",
            "",
            None,
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (503, Some("bridge_media_unavailable"))
    );

    // Без ссылки — 404.
    let (status, body) = server
        .call(
            reqwest::Method::GET,
            "/api/uploads/tgp-42-unknown",
            "",
            None,
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("file_not_found"))
    );
}

/// Миграция: скачанные на диск файлы Telegram становятся ссылками и
/// удаляются; повторный запуск ничего не переносит повторно.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "один сквозной сценарий")]
async fn admin_migrate_moves_cached_files_to_links() {
    let server = start().await;
    let (token, user) = register(&server, "quddy").await;
    let now = bs_server::state::now_ms();
    server
        .state
        .db
        .transaction(move |tx| {
            // Админ и «марионетка» — от её имени мост пишет сообщения.
            tx.execute(
                "INSERT INTO users (id, username, password_hash, is_admin, created_at) \
                 VALUES ('puppet1', 'puppet1', 'x', 0, ?)",
                bs_server::params![now],
            )?;
            tx.execute(
                "UPDATE users SET is_admin = 1 WHERE id = ?",
                bs_server::params![&user],
            )?;
            tx.execute(
                "INSERT INTO dm_channels (id, owner_id, created_at) \
                 VALUES ('dc1', ?, ?)",
                bs_server::params![&user, now],
            )?;
            tx.execute(
                "INSERT INTO dm_messages (id, dm_channel_id, user_id, content, type, created_at) \
                 VALUES ('dm1', 'dc1', 'puppet1', 'файл', 'user', ?)",
                bs_server::params![now],
            )?;
            tx.execute(
                "INSERT INTO bs_personal_accounts \
                 (id, user_id, kind, remote_id, display, secret, state, created_at) \
                 VALUES ('acc1', ?, 'telegram', '1', 'tg', 'secret', 'pending', ?)",
                bs_server::params![&user, now],
            )?;
            tx.execute(
                "INSERT INTO bs_personal_chats \
                 (id, account_id, remote_chat, title, grouped, dm_channel_id, puppet_id, created_at) \
                 VALUES ('pc1', 'acc1', '-100123', 'Чат', 0, 'dc1', 'puppet1', ?)",
                bs_server::params![now],
            )?;
            tx.execute(
                "INSERT INTO bs_personal_messages \
                 (account_id, remote_chat, remote_id, dm_message_id) \
                 VALUES ('acc1', '-100123', '42', 'dm1')",
                bs_server::params![],
            )?;
            tx.execute(
                "INSERT INTO attachments \
                 (id, uploader_id, message_id, dm_message_id, filename, original_name, \
                  mimetype, size, thumbnail_filename, width, height, duration, playable, created_at) \
                 VALUES ('att1', NULL, NULL, 'dm1', '1234567890.jpg', 'photo.jpg', \
                 'image/jpeg', 555, NULL, NULL, NULL, NULL, NULL, ?)",
                bs_server::params![now],
            )
        })
        .await
        .expect("посев");

    // Не админ — отказ.
    let (stranger, _) = register(&server, "stranger").await;
    let (status, body) = server
        .call(
            reqwest::Method::POST,
            "/api/rustspace/admin/bridge-media/migrate",
            &stranger,
            Some(json!({})),
        )
        .await;
    assert_eq!((status, body["code"].as_str()), (403, Some("forbidden")));

    // dryRun — только отчёт, ничего не меняется.
    let (status, body) = server
        .call(
            reqwest::Method::POST,
            "/api/rustspace/admin/bridge-media/migrate",
            &token,
            Some(json!({"dryRun": true})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (
            body["migrated"].as_u64(),
            body["deletedFiles"].as_u64(),
            body["dryRun"].as_bool()
        ),
        (Some(1), Some(0), Some(true))
    );
    let rows = server
        .state
        .db
        .transaction(|tx| tx.query("SELECT filename FROM bs_bridge_media", bs_server::params![]))
        .await
        .expect("запрос");
    assert!(rows.is_empty());

    // Реальный прогон: строка-ссылка появляется, файл считается удалённым.
    let (status, body) = server
        .call(
            reqwest::Method::POST,
            "/api/rustspace/admin/bridge-media/migrate",
            &token,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (
            body["migrated"].as_u64(),
            body["deletedFiles"].as_u64(),
            body["freedBytes"].as_i64()
        ),
        (Some(1), Some(1), Some(555))
    );
    let rows = server
        .state
        .db
        .transaction(|tx| tx.query("SELECT filename FROM bs_bridge_media", bs_server::params![]))
        .await
        .expect("запрос");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text("filename").expect("имя"), "1234567890.jpg");

    // Повторный прогон: уже прокси — ничего не переносится.
    let (status, body) = server
        .call(
            reqwest::Method::POST,
            "/api/rustspace/admin/bridge-media/migrate",
            &token,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["migrated"].as_u64(), Some(0));

    // Мигрированный файл теперь раздаётся как прокси: аккаунта нет — 503.
    let (status, body) = server
        .call(
            reqwest::Method::GET,
            "/api/uploads/1234567890.jpg",
            "",
            None,
        )
        .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (503, Some("bridge_media_unavailable"))
    );
}
