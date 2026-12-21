//! ツイキャスのコメント取得(ログイン不要)。
//!
//! 2026年11月の再開後、公式API(v2)でコメントを読むにはログインが必要になったので、
//! ブラウザの視聴ページ(ログインしていない人)と同じ手順で読む:
//! 1. `streamserver.php?target=ユーザー&mode=client` で、今の配信の番号(movie.id)と配信中か(movie.live)
//! 2. `eventpubsuburl.php` に movie_id をPOSTすると、コメントのWebSocketのURL(url)が届く
//! 3. そのWebSocketに、コメント・ギフトがJSONの配列で流れてくる
//!
//! 視聴者数は `streamchecker.php`(タブ区切りの4つ目が今見ている人数)。
//! 合言葉のある配信(合言葉配信)は読めない。ツイキャス側の仕様変更で動かなくなる可能性がある。

use regex::Regex;
use std::sync::OnceLock;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const BASE: &str = "https://twitcasting.tv";

/// 入力(ツイキャスのURLかユーザーID)から、ユーザーIDを取り出す。
/// 例: `https://twitcasting.tv/c:abc/movie/123` → `c:abc`、`@abc` → `abc`
pub fn parse_target(input: &str) -> Result<String, String> {
    static URL: OnceLock<Regex> = OnceLock::new();
    static ID: OnceLock<Regex> = OnceLock::new();
    let s = input.trim();
    let err = || "ツイキャスのURL(https://twitcasting.tv/ユーザーID)か、ユーザーIDを入力してください".to_string();
    let url = URL.get_or_init(|| Regex::new(r"twitcasting\.tv/([A-Za-z0-9_:\-]+)").unwrap());
    if let Some(c) = url.captures(s) {
        let id = &c[1];
        // twitcasting.tv/xxx.php などのページは、ユーザーのページではない
        return if id.is_empty() { Err(err()) } else { Ok(id.to_string()) };
    }
    if s.contains('/') || s.contains('.') {
        return Err(err());
    }
    let id = ID.get_or_init(|| Regex::new(r"^@?([A-Za-z0-9_:\-]+)$").unwrap());
    match id.captures(s) {
        Some(c) => Ok(c[1].to_string()),
        None => Err(err()),
    }
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(UA)
        .connect_timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// streamserver.php の応答から、配信中なら配信の番号を取り出す。
/// Ok(None)は「配信していない」、Errは「ユーザーが見つからない」
pub fn parse_stream_server(v: &serde_json::Value) -> Result<Option<u64>, String> {
    let movie = v.get("movie").ok_or_else(|| "ツイキャスのユーザーが見つかりません(IDを確かめてください)".to_string())?;
    let id = movie.get("id").and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok())));
    let live = movie.get("live").and_then(|x| x.as_bool()).unwrap_or(false);
    Ok(if live { id } else { None })
}

/// 配信中なら配信の番号(配信していなければNone)
/// userはparse_targetで取り出したもの(英数字と _ : - だけなので、URLにそのまま入れてよい)
pub async fn fetch_live(client: &reqwest::Client, user: &str) -> Result<Option<u64>, String> {
    let url = format!("{BASE}/streamserver.php?target={}&mode=client&player=pc_web", user);
    let v: serde_json::Value = client
        .get(&url)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("ツイキャスに繋がりません: {e}"))?
        .json()
        .await
        .map_err(|e| format!("ツイキャスの応答が読めません: {e}"))?;
    parse_stream_server(&v)
}

/// コメントのWebSocketのURLをもらう
pub async fn fetch_socket_url(client: &reqwest::Client, movie_id: u64) -> Result<String, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let form = [("movie_id", movie_id.to_string()), ("__n", now.to_string()), ("password", String::new())];
    let resp = client
        .post(format!("{BASE}/eventpubsuburl.php"))
        .form(&form)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("ツイキャスに繋がりません: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("ツイキャスのコメントの入口がもらえません({})。合言葉のある配信は読めません", resp.status().as_u16()));
    }
    let v: serde_json::Value = resp.json().await.map_err(|e| format!("ツイキャスの応答が読めません: {e}"))?;
    let url = v.get("url").and_then(|x| x.as_str()).unwrap_or_default();
    if url.is_empty() {
        return Err("ツイキャスのコメントの入口が空でした。合言葉のある配信は読めません".into());
    }
    // 視聴ページと同じく、ギフトも届くようにする
    let sep = if url.contains('?') { '&' } else { '?' };
    Ok(format!("{url}{sep}gift=1"))
}

/// streamchecker.php の応答(タブ区切り)から、今見ている人数を取り出す(配信していなければNone)
pub fn parse_stream_checker(text: &str) -> Option<u64> {
    let cols: Vec<&str> = text.trim_end_matches(['\r', '\n']).split('\t').collect();
    // 1つ目が配信の番号(配信していない時は空)、4つ目が今見ている人数
    if cols.first().map_or(true, |s| s.trim().is_empty()) {
        return None;
    }
    cols.get(3)?.trim().parse().ok()
}

pub async fn fetch_viewers(client: &reqwest::Client, user: &str) -> Option<u64> {
    let url = format!("{BASE}/streamchecker.php?u={}&v=999", user);
    let text = client.get(&url).timeout(std::time::Duration::from_secs(15)).send().await.ok()?.text().await.ok()?;
    parse_stream_checker(&text)
}

/// WebSocketに届くもの(使うものだけ)
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Comment(Comment),
    Gift { id: String, name: String, item: String, message: String, avatar: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Comment {
    pub id: String,
    /// 書かれた時刻(ミリ秒)
    pub at: i64,
    pub name: String,
    /// ユーザーID(c:xxx など)
    pub screen_name: String,
    pub avatar: Option<String>,
    pub message: String,
}

fn str_of(v: &serde_json::Value, key: &str) -> String {
    match v.get(key) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn avatar_of(v: &serde_json::Value) -> Option<String> {
    let s = str_of(v, "profileImage");
    if s.is_empty() {
        None
    } else if let Some(rest) = s.strip_prefix("//") {
        Some(format!("https://{rest}"))
    } else {
        Some(s)
    }
}

/// WebSocketの1回分(JSONの配列)を読む
pub fn parse_events(text: &str) -> Vec<Event> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in &items {
        match e.get("type").and_then(|t| t.as_str()) {
            Some("comment") => {
                let author = e.get("author").cloned().unwrap_or_default();
                let screen_name = str_of(&author, "screenName");
                let mut name = str_of(&author, "name");
                if name.trim().is_empty() {
                    name = screen_name.clone();
                }
                out.push(Event::Comment(Comment {
                    id: str_of(e, "id"),
                    at: e.get("createdAt").and_then(|x| x.as_i64()).unwrap_or(0),
                    name,
                    screen_name,
                    avatar: avatar_of(&author),
                    message: str_of(e, "message"),
                }));
            }
            Some("gift") => {
                let sender = e.get("sender").cloned().unwrap_or_default();
                let mut name = str_of(&sender, "name");
                if name.trim().is_empty() {
                    name = str_of(&sender, "screenName");
                }
                let item = e.get("item").map(|i| str_of(i, "name")).unwrap_or_default();
                out.push(Event::Gift { id: str_of(e, "id"), name, item, message: str_of(e, "message"), avatar: avatar_of(&sender) });
            }
            _ => {}
        }
    }
    out
}

/// 配信前チェック・接続確認用: 配信中で、コメントの入口がもらえるか確かめる。(配信中か, 説明)
pub async fn check(input: &str) -> (bool, String) {
    let user = match parse_target(input) {
        Ok(u) => u,
        Err(e) => return (false, e),
    };
    let client = client();
    match fetch_live(&client, &user).await {
        Ok(Some(movie)) => match fetch_socket_url(&client, movie).await {
            Ok(_) => (true, format!("配信中({user} / {movie})")),
            Err(e) => (false, e),
        },
        Ok(None) => (false, format!("{user} は配信していません")),
        Err(e) => (false, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        let p = |s: &str| parse_target(s).unwrap();
        assert_eq!(p("https://twitcasting.tv/c:abc"), "c:abc");
        assert_eq!(p("https://twitcasting.tv/c:abc/movie/844329234"), "c:abc");
        assert_eq!(p("twitcasting.tv/abc_123?ref=x"), "abc_123");
        assert_eq!(p("g:1234567890"), "g:1234567890");
        assert_eq!(p("@abc"), "abc");
        assert_eq!(p(" abc "), "abc");
        assert!(parse_target("").is_err());
        assert!(parse_target("https://example.com/abc").is_err());
    }

    #[test]
    fn parses_stream_server() {
        let v: serde_json::Value = serde_json::from_str(r#"{"movie":{"id":844329234,"live":true},"hls":{}}"#).unwrap();
        assert_eq!(parse_stream_server(&v), Ok(Some(844329234)));
        let v: serde_json::Value = serde_json::from_str(r#"{"movie":{"id":843969066,"live":false}}"#).unwrap();
        assert_eq!(parse_stream_server(&v), Ok(None));
        let v: serde_json::Value = serde_json::from_str("{}").unwrap();
        assert!(parse_stream_server(&v).is_err());
    }

    #[test]
    fn parses_stream_checker() {
        assert_eq!(parse_stream_checker("844329234\t0\t766\t16\t4\t395\t10136\tabc\t\t\t0\n"), Some(16));
        assert_eq!(parse_stream_checker("\t7\t0\t0\t4\t0\t0\t\t\t\t0\t3157\n"), None);
        assert_eq!(parse_stream_checker(""), None);
    }

    #[test]
    fn parses_comment_and_gift() {
        let text = r#"[{"type":"comment","id":34107291706,"message":"明日行く","createdAt":1797836030000,"author":{"id":"c:x","name":"ぬ","screenName":"c:x","profileImage":"https://img/a.jpg","grade":0},"numComments":760},
            {"type":"gift","id":"g1","message":"どうぞ","item":{"name":"お茶"},"sender":{"name":"","screenName":"c:y","profileImage":"//img/b.jpg"}},
            {"type":"pin_message","message":"x"}]"#;
        let ev = parse_events(text);
        assert_eq!(ev.len(), 2);
        assert_eq!(
            ev[0],
            Event::Comment(Comment {
                id: "34107291706".into(),
                at: 1797836030000,
                name: "ぬ".into(),
                screen_name: "c:x".into(),
                avatar: Some("https://img/a.jpg".into()),
                message: "明日行く".into(),
            })
        );
        assert_eq!(
            ev[1],
            Event::Gift { id: "g1".into(), name: "c:y".into(), item: "お茶".into(), message: "どうぞ".into(), avatar: Some("https://img/b.jpg".into()) }
        );
        assert!(parse_events("[]").is_empty());
        assert!(parse_events("not json").is_empty());
    }

    /// 本物のツイキャスで確かめる(ネットに繋ぐので普段は動かさない):
    /// TWITCASTING_USER=配信中のユーザーID cargo test reads_real_twitcasting -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn reads_real_twitcasting() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
        let user = std::env::var("TWITCASTING_USER").expect("TWITCASTING_USER");
        let client = client();
        let movie = fetch_live(&client, &user).await.unwrap().expect("配信中ではありません");
        println!("movie={movie} viewers={:?}", fetch_viewers(&client, &user).await);
        let url = fetch_socket_url(&client, movie).await.unwrap();
        let mut req = url.into_client_request().unwrap();
        req.headers_mut().insert("User-Agent", UA.parse().unwrap());
        req.headers_mut().insert("Origin", BASE.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(40);
        let mut n = 0;
        while let Ok(Some(Ok(m))) = tokio::time::timeout_at(deadline, ws.next()).await {
            let text = match m {
                Message::Text(t) => t.to_string(),
                Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                _ => continue,
            };
            for e in parse_events(&text) {
                println!("{e:?}");
                n += 1;
            }
        }
        println!("届いた数: {n}");
    }
}
