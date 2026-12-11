//! Раздача загруженных файлов (`routes/uploads.ts`).

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, RANGE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::error::ApiError;
use crate::state::AppState;
use crate::{files, params};

/// `encodeURIComponent`.
#[must_use]
pub fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Диапазон из заголовка `Range` для файла длиной `size`: первый и последний
/// байт. `Err` — диапазон вне файла.
fn parse_range(value: &str, size: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return Ok(None);
    };
    // Несколько диапазонов разом не отдаются: берётся первый, как у оригинала.
    let spec = spec.split(',').next().unwrap_or_default().trim();
    let Some((first, last)) = spec.split_once('-') else {
        return Ok(None);
    };
    let (first, last) = (first.trim(), last.trim());
    if size == 0 {
        return Err(());
    }
    let (start, end) = if first.is_empty() {
        let suffix: u64 = last.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        (size.saturating_sub(suffix), size - 1)
    } else {
        let start: u64 = first.parse().map_err(|_| ())?;
        let end = if last.is_empty() {
            size - 1
        } else {
            last.parse::<u64>().map_err(|_| ())?.min(size - 1)
        };
        (start, end)
    };
    if start > end || start >= size {
        Err(())
    } else {
        Ok(Some((start, end)))
    }
}

/// Общие заголовки раздачи файла: кэш, MIME, CSP, поддержка Range.
fn file_headers(mimetype: &str, original: &str) -> HeaderMap {
    let mut out = HeaderMap::new();
    let fixed = HeaderValue::from_static;
    out.insert(CACHE_CONTROL, fixed("public, max-age=31536000, immutable"));
    out.insert(
        CONTENT_TYPE,
        HeaderValue::from_str(mimetype).unwrap_or_else(|_| fixed("application/octet-stream")),
    );
    out.insert(
        CONTENT_SECURITY_POLICY,
        fixed("default-src 'none'; style-src 'unsafe-inline'; img-src 'self'"),
    );
    out.insert(ACCEPT_RANGES, fixed("bytes"));
    // Всё, что браузер мог бы исполнить или отрисовать как страницу, отдаётся
    // только на скачивание.
    let inline = mimetype != "image/svg+xml"
        && (mimetype.starts_with("image/")
            || mimetype.starts_with("video/")
            || mimetype.starts_with("audio/"));
    if !inline
        && let Ok(value) = HeaderValue::from_str(&format!(
            "attachment; filename=\"{}\"",
            encode_uri_component(original)
        ))
    {
        out.insert(CONTENT_DISPOSITION, value);
    }
    out
}

/// Файл Telegram по прокси: байты не хранятся, а берутся из Telegram на
/// каждый запрос. Ссылка живёт в `bs_bridge_media`.
async fn proxy_file(state: &AppState, filename: &str, headers: HeaderMap) -> Response {
    let missing = || ApiError::not_found("file_not_found").into_response();
    let unavailable = || {
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "bridge_media_unavailable").into_response()
    };
    let name = filename.to_owned();
    let row = state
        .db
        .transaction(move |tx| {
            let row = tx.query_one(
                "SELECT account_id, remote_chat, remote_id, name, mimetype, size \
                 FROM bs_bridge_media WHERE filename = ?",
                params![&name],
            )?;
            Ok::<_, ApiError>(match row {
                Some(row) => Some((
                    row.text("account_id")?,
                    row.text("remote_chat")?,
                    row.int("remote_id")?,
                    row.text("name")?,
                    row.text("mimetype")?,
                    row.int("size")?,
                )),
                None => None,
            })
        })
        .await
        .ok()
        .flatten();
    let Some((account, chat, remote_id, original, mimetype, size)) = row else {
        // Не файл сообщения — могла быть аватарка мостового профиля.
        return proxy_photo(state, filename).await;
    };
    let Ok(remote_id) = i32::try_from(remote_id) else {
        return missing();
    };
    let Some(link) = state.personal.link(&account) else {
        return unavailable();
    };
    let Some(tg) = link.telegram() else {
        return unavailable();
    };
    // Размер из базы — снимок на момент приёма сообщения; Range проверяем
    // только когда он известен (иначе Telegram сам решит, сколько отдать).
    let size = if size > 0 { Some(size as u64) } else { None };
    let range = size.and_then(|size| {
        headers
            .get(RANGE)
            .and_then(|value| value.to_str().ok())
            .map(|value| parse_range(value, size))
    });
    let mut out = file_headers(&mimetype, &original);
    let fixed = HeaderValue::from_static;
    if range == Some(Err(())) {
        out.insert(
            CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes */{}", size.unwrap_or(0)))
                .unwrap_or_else(|_| fixed("bytes */0")),
        );
        return (StatusCode::RANGE_NOT_SATISFIABLE, out).into_response();
    }
    let range = range.and_then(|result| result.ok().flatten());
    match tg.stream_media(&chat, remote_id, range).await {
        Ok((_, body)) => {
            let status = match range {
                Some((start, end)) => {
                    if let Ok(value) =
                        HeaderValue::from_str(&format!("bytes {start}-{end}/{}", size.unwrap_or(0)))
                    {
                        out.insert(CONTENT_RANGE, value);
                    }
                    out.insert(CONTENT_LENGTH, HeaderValue::from(end - start + 1));
                    StatusCode::PARTIAL_CONTENT
                }
                None => {
                    if let Some(size) = size {
                        out.insert(CONTENT_LENGTH, HeaderValue::from(size));
                    }
                    StatusCode::OK
                }
            };
            (status, out, body).into_response()
        }
        Err(err) => {
            tracing::warn!(%err, file = %filename, "личный мост: прокси-файл не отдан");
            ApiError::new(StatusCode::BAD_GATEWAY, "bridge_media_unavailable").into_response()
        }
    }
}

/// Аватарка из Telegram: байты не хранятся, ссылка живёт в `bs_bridge_photos`.
async fn proxy_photo(state: &AppState, filename: &str) -> Response {
    let missing = || ApiError::not_found("file_not_found").into_response();
    let unavailable = || {
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "bridge_media_unavailable").into_response()
    };
    let name = filename.to_owned();
    let row = state
        .db
        .transaction(move |tx| {
            let row = tx.query_one(
                "SELECT account_id, remote_chat FROM bs_bridge_photos WHERE filename = ?",
                params![&name],
            )?;
            Ok::<_, ApiError>(match row {
                Some(row) => Some((row.text("account_id")?, row.text("remote_chat")?)),
                None => None,
            })
        })
        .await
        .ok()
        .flatten();
    let Some((account, chat)) = row else {
        return missing();
    };
    let Some(link) = state.personal.link(&account) else {
        return unavailable();
    };
    let Some(tg) = link.telegram() else {
        return unavailable();
    };
    let mut out = file_headers("image/jpeg", "photo.jpg");
    // Фото целиком и небольшое: диапазоны не объявляем, хотя бы один RPC.
    out.remove(ACCEPT_RANGES);
    match tg.stream_profile_photo(&chat).await {
        Ok((size, body)) => {
            if let Some(size) = size {
                out.insert(CONTENT_LENGTH, HeaderValue::from(size));
            }
            (StatusCode::OK, out, body).into_response()
        }
        Err(err) => {
            tracing::warn!(%err, file = %filename, "личный мост: фото профиля не отдано");
            ApiError::new(StatusCode::BAD_GATEWAY, "bridge_media_unavailable").into_response()
        }
    }
}

fn file_body(file: tokio::fs::File, length: u64) -> Body {
    let stream = futures_util::stream::unfold((file, length), |(mut file, left)| async move {
        if left == 0 {
            return None;
        }
        let mut chunk = vec![0u8; usize::try_from(left.min(64 * 1024)).unwrap_or(64 * 1024)];
        match file.read(&mut chunk).await {
            Ok(0) => None,
            Ok(read) => {
                chunk.truncate(read);
                Some((
                    Ok::<_, std::io::Error>(axum::body::Bytes::from(chunk)),
                    (file, left - read as u64),
                ))
            }
            Err(error) => Some((Err(error), (file, 0))),
        }
    });
    Body::from_stream(stream)
}

/// `GET /api/uploads/:filename`.
pub async fn get(
    State(state): State<AppState>,
    Path(filename): Path<String>,
    headers: HeaderMap,
) -> Response {
    let missing = || ApiError::not_found("file_not_found").into_response();
    let safe = files::basename(&filename).to_owned();
    let Some(path) = files::upload_path(&state.config, &filename) else {
        return missing();
    };
    let Ok(mut file) = tokio::fs::File::open(&path).await else {
        // На диске файла нет: если есть ссылка на Telegram — отдаём байты
        // прямо из Telegram (новые прокси-файлы и мигрированные старые),
        // иначе считаем файл потерянным.
        return proxy_file(&state, &filename, headers).await;
    };
    let Ok(meta) = file.metadata().await else {
        return missing();
    };
    if !meta.is_file() {
        return missing();
    }
    let size = meta.len();
    let lookup = safe.clone();
    let known = state
        .db
        .transaction(move |tx| {
            let row = tx.query_one(
                "SELECT original_name, mimetype FROM attachments WHERE filename = ?",
                params![&lookup],
            )?;
            Ok::<_, ApiError>(match row {
                Some(row) => Some((row.text("original_name")?, row.text("mimetype")?)),
                None => None,
            })
        })
        .await
        .ok()
        .flatten();
    let (original, mimetype) = match known {
        Some((original, mimetype)) => (original, mimetype),
        None => (
            safe.clone(),
            crate::routes::files::mimetype_for(&safe)
                .unwrap_or("application/octet-stream")
                .to_owned(),
        ),
    };

    let mut out = file_headers(&mimetype, &original);
    let fixed = HeaderValue::from_static;

    let range = headers
        .get(RANGE)
        .and_then(|value| value.to_str().ok())
        .map(|value| parse_range(value, size));
    match range {
        Some(Err(())) => {
            out.insert(
                CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{size}"))
                    .unwrap_or_else(|_| fixed("bytes */0")),
            );
            (StatusCode::RANGE_NOT_SATISFIABLE, out).into_response()
        }
        Some(Ok(Some((start, end)))) => {
            if file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
                return missing();
            }
            let length = end - start + 1;
            if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
                out.insert(CONTENT_RANGE, value);
            }
            out.insert(CONTENT_LENGTH, HeaderValue::from(length));
            (StatusCode::PARTIAL_CONTENT, out, file_body(file, length)).into_response()
        }
        _ => {
            out.insert(CONTENT_LENGTH, HeaderValue::from(size));
            (StatusCode::OK, out, file_body(file, size)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-4", 10), Ok(Some((0, 4))));
        assert_eq!(parse_range("bytes=5-", 10), Ok(Some((5, 9))));
        assert_eq!(parse_range("bytes=-3", 10), Ok(Some((7, 9))));
        assert_eq!(parse_range("bytes=2-999", 10), Ok(Some((2, 9))));
        assert_eq!(parse_range("bytes=10-", 10), Err(()));
        assert_eq!(parse_range("bytes=5-2", 10), Err(()));
        assert_eq!(parse_range("bytes=x-2", 10), Err(()));
        assert_eq!(parse_range("items=0-1", 10), Ok(None));
        assert_eq!(parse_range("bytes=0-0", 0), Err(()));
    }

    #[test]
    fn names_in_headers_are_percent_encoded() {
        assert_eq!(
            encode_uri_component("отчёт (1).pdf"),
            "%D0%BE%D1%82%D1%87%D1%91%D1%82%20(1).pdf"
        );
        assert_eq!(encode_uri_component("a\"b\r\n.txt"), "a%22b%0D%0A.txt");
    }
}
