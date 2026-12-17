//! Exercise both sockets through the worker, including a reused container ID.
use super::*;
use crate::model::{Command, Settings};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
};

async fn request(socket: &mut UnixStream, kind: u32) -> String {
    let mut header = [0; 14];
    socket.read_exact(&mut header).await.unwrap();
    assert_eq!(&header[..6], b"i3-ipc");
    let len = u32::from_ne_bytes(header[6..10].try_into().unwrap());
    assert_eq!(header[10..], kind.to_ne_bytes());
    let mut body = vec![0; len as usize];
    socket.read_exact(&mut body).await.unwrap();
    String::from_utf8(body).unwrap()
}

async fn send(socket: &mut UnixStream, kind: u32, value: Value) {
    let bytes = serde_json::to_vec(&value).unwrap();
    socket.write_all(b"i3-ipc").await.unwrap();
    socket
        .write_all(&(bytes.len() as u32).to_ne_bytes())
        .await
        .unwrap();
    socket.write_all(&kind.to_ne_bytes()).await.unwrap();
    socket.write_all(&bytes).await.unwrap();
}

async fn snapshot(client: &mut UnixStream) {
    let r = json!({"x":0,"y":0,"width":1024,"height":768});
    request(client, 4).await;
    send(
        client,
        4,
        json!({"type":"root","rect":r,"id":1,"nodes":[
            {"type":"output","name":"DP-1","id":2,"rect":r,"nodes":[
                {"type":"workspace","name":"1","id":3,"rect":r,"focus":[4],"nodes":[
                    {"type":"con","id":4,"rect":r,"app_id":"editor","focused":true,"name":"File"}
                ]}
            ]}
        ]}),
    )
    .await;
    request(client, 3).await;
    send(
        client,
        3,
        json!([{"name":"DP-1","rect":r,"active":true,"focused":true,"current_workspace":"1"}]),
    )
    .await;
}

async fn accept(server: &UnixListener) -> (UnixStream, UnixStream) {
    let (mut client, _) = server.accept().await.unwrap();
    let (mut events, _) = server.accept().await.unwrap();
    request(&mut events, 2).await;
    send(&mut events, 2, json!({"success":true})).await;
    snapshot(&mut client).await;
    (client, events)
}

#[tokio::test]
async fn focus_burst_and_reused_ids_after_disconnect() {
    time::timeout(Duration::from_secs(5), async {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mock.sock");
        let server = UnixListener::bind(&path).unwrap();
        let (updates, mut view) = watch::channel(Arc::new(View::default()));
        let (_settings_tx, settings) = watch::channel(Settings::default());
        let (tx, commands) = mpsc::channel(8);
        let worker = tokio::spawn(run_at(
            Context {
                settings,
                updates,
                commands,
            },
            path,
        ));
        let (mut client, mut events) = accept(&server).await;
        view.changed().await.unwrap();
        let epoch = view.borrow().screens[0].epoch;
        assert_ne!(epoch, 0);
        for _ in 0..2 {
            send(&mut events, 0x80000003, json!({"change":"focus"})).await;
        }
        snapshot(&mut client).await;
        view.changed().await.unwrap();
        assert_eq!(view.borrow().screens[0].focus_revision, 3);
        drop((client, events));
        view.changed().await.unwrap();
        assert!(view.borrow().screens.is_empty() && view.borrow().error.is_some());

        let mut close = Command::new(Service::Desktop, "close", "4");
        tx.send(close.clone()).await.unwrap();
        let (mut client, _events) = accept(&server).await;
        view.changed().await.unwrap();
        let fresh = view.borrow().screens[0].epoch;
        assert_ne!(fresh, epoch);
        close.epoch = epoch;
        tx.send(close).await.unwrap();
        let mut focus = Command::new(Service::Desktop, "focus", "4");
        focus.epoch = fresh;
        tx.send(focus).await.unwrap();
        snapshot(&mut client).await;
        assert_eq!(request(&mut client, 0).await, "[con_id=4] focus");
        send(&mut client, 0, json!([{"success":true}])).await;
        snapshot(&mut client).await;
        drop(tx);
        worker.await.unwrap();
    })
    .await
    .unwrap();
}
