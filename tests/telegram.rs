//! The Telegram client against a fake local server.

use nagbot::messenger::Messenger;
use nagbot::telegram::{Telegram, Token};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Obviously fake, and not shaped like a real token.
const TOKEN: &str = "fake-token-for-tests";
const OWNER: i64 = 1001;

/// Answers each connection with the next body, then stops listening.
async fn fake_server(answers: Vec<(&'static str, String)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        for (status, body) in answers {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let answer = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    address
}

fn client(server: &str) -> Telegram {
    Telegram::with_server(server, Token::new(TOKEN.into()), OWNER).unwrap()
}

fn update(id: i64, chat: i64, from: i64, text: &str) -> String {
    format!(
        r#"{{"update_id":{id},"message":{{"chat":{{"id":{chat}}},"from":{{"id":{from}}},"date":1798000000,"text":"{text}"}}}}"#
    )
}

#[tokio::test]
async fn only_the_owner_is_heard() {
    let updates = [
        update(1, 2002, 2002, "stranger"),
        update(2, OWNER, OWNER, "owner"),
        update(3, -500, OWNER, "owner in a group"),
        update(4, OWNER, 2002, "stranger in the owner's chat"),
    ]
    .join(",");
    let server = fake_server(vec![
        ("200 OK", format!(r#"{{"ok":true,"result":[{updates}]}}"#)),
        ("200 OK", r#"{"ok":true,"result":[]}"#.into()),
    ])
    .await;
    let heard: Vec<_> = client(&server).receive().await.unwrap().into_iter().filter_map(|m| m.text).collect();
    assert_eq!(heard, ["owner"]);
}

#[tokio::test]
async fn the_token_never_appears_in_errors() {
    // Nobody listening, an error that quotes the token, and a broken reply.
    let refused = "http://127.0.0.1:1".to_owned();
    let quoted = fake_server(vec![(
        "401 Unauthorized",
        format!(r#"{{"ok":false,"description":"bad token {TOKEN}"}}"#),
    )])
    .await;
    let broken = fake_server(vec![("502 Bad Gateway", "<html>".into())]).await;

    for server in [refused, quoted, broken] {
        let error = client(&server).send("hello").await.unwrap_err();
        for text in [format!("{error}"), format!("{error:#}"), format!("{error:?}")] {
            assert!(!text.contains(TOKEN), "leaked in an error");
        }
    }
    assert_eq!(format!("{:?}", Token::new(TOKEN.into())), "[hidden]");
}
