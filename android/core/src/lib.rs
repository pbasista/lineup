//! Android adapter. The queue, persistence and HTTP server run on a single
//! background thread; no Java calls, locks or Rust work on MediaCodec callbacks.
mod bridge;
mod download;
mod engagement;
#[path = "../../../src/shared/identity.rs"]
mod identity;
#[path = "../../../src/immich.rs"]
mod immich;
mod lan_name;
#[path = "../../../src/library/model.rs"]
mod library_model;
mod live;
mod media_cache;
#[path = "../../../src/network.rs"]
mod network;
#[path = "../../../src/shared/osd.rs"]
mod osd;
mod overlay;
mod photos;
#[path = "../../../src/shared/playback.rs"]
mod playback;
mod playback_jni;
mod presentation;
mod queue;
mod remote;
mod requests;
mod resolver;
#[path = "../../../src/shared/settings.rs"]
mod settings;
use photos::cache;
mod web;
#[path = "../../../src/shared/youtube.rs"]
mod youtube;
mod youtube_policy;

use std::{net::Ipv4Addr, path::Path, sync::Mutex, time::Duration};

use anyhow::{Context, Result};
use bytes::Bytes;
use jni::{
    JNIEnv,
    objects::{JByteArray, JClass, JObject, JString, JValue},
    sys::jboolean,
};
use qrcodegen::{QrCode, QrCodeEcc};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

type Reply = oneshot::Sender<Result<Value, String>>;

enum Message {
    Command(Value),
    Request(Value, Reply),
    Image(Bytes),
}

// There is one service per Android process. Clones only live for a nonblocking
// send; closing the channel must not depend on outstanding HTTP connections.
static CONTROL: Mutex<Option<mpsc::Sender<Message>>> = Mutex::new(None);

fn send(message: Message) -> bool {
    CONTROL
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|tx| tx.try_send(message).is_ok())
}

fn address(url: &str) -> Result<Value> {
    let qr = QrCode::encode_text(url, QrCodeEcc::Medium).context("Encode controller URL")?;
    let mut bits = String::with_capacity((qr.size() * qr.size()) as usize);
    for y in 0..qr.size() {
        for x in 0..qr.size() {
            bits.push(if qr.get_module(x, y) { '1' } else { '0' });
        }
    }
    Ok(json!({"url":url,"qr":bits,"size":qr.size()}))
}

fn native_action(op: &str) -> bool {
    matches!(
        op,
        "play"
            | "playlist_play"
            | "pause"
            | "toggle"
            | "resume"
            | "seek"
            | "next"
            | "previous"
            | "stop"
            | "settings"
            | "shuffle"
            | "audio_track"
            | "subtitle"
            | "subtitles"
            | "repeat"
            | "mode"
            | "volume"
            | "photo"
    )
}

async fn run(
    dir: &Path,
    device: Value,
    mut ip: Ipv4Addr,
    mut emit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let mut queue = queue::Queue::open(dir)?;
    let version = option_env!("LINEUP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    queue.extras_mut().insert("version".into(), json!(version));
    let local_name = identity::local_hostname();
    queue
        .extras_mut()
        .insert("local_hostname".into(), json!(local_name));
    let mut names = tokio::task::JoinSet::<Option<(String, bool)>>::new();
    live::load_snapshot_links(dir);
    let mut stills = live::Stills::new(dir);
    let mut photos = photos::Photos::open(dir).await?;
    photos.set_reduced_motion(device["reduced_motion"] == true);
    let mut presentation = presentation::Presentation::default();
    let mut calls = requests::Calls::default();
    let mut sources = requests::Sources::default();
    let (tx, mut commands) = mpsc::channel(128);
    let (mut publisher, web) = web::channels(device, tx.clone(), photos.backend().clone());
    let mut clients = web.client_count();
    let mut initial = queue.apply(json!({"op":"init"}))?;
    presentation.sync(&photos, &mut queue, &mut initial, true)?;
    initial["model"] = queue.tv_model();
    let (url, mut server) = web::serve(dir, ip, web.clone()).await?;
    queue.extras_mut().insert("base_url".into(), json!(&url));
    publisher.update(&queue, true, None)?;
    *CONTROL.lock().unwrap() = Some(tx);
    emit(address(&url)?)?;
    emit(initial)?;
    let mut checkpoint = tokio::time::Instant::now();
    let mut pending = false;
    // The resolver handles one playlist at a time. Keep its browser receipt
    // here, not in the playback state polled by every connected client.
    let mut importing: Option<(Value, Reply)> = None;
    loop {
        let message = tokio::select! {
            msg = commands.recv() => match msg {Some(msg)=>msg, None=>break},
            Ok(()) = clients.changed() => {
                let count = *clients.borrow_and_update();
                emit(json!({"clientCount":count}))?;
                continue;
            }
            Some(Ok(Some((name, verified)))) = names.join_next(), if !names.is_empty() => {
                if verified {
                    web.set_verified_host(Some(&name));
                }
                queue.extras_mut().insert("hostname".into(), Value::String(name));
                publisher.update(&queue, false, None)?;
                continue;
            }
            effect = stills.event()=> {
                let mut status=effect["still"].clone();
                status.as_object_mut().unwrap().remove("path");
                let last=queue.extras_mut().entry("still").or_insert_with(||json!({}));
                if last["key"]!=status["key"] || status["failed"]!=true {*last=status;}
                else {last["failed"]=json!(true);}
                emit(effect)?;
                publisher.update(&queue,false,None)?;
                continue;
            }
            source = sources.ready() => {
                let key=match source{Ok(effect)=>{emit(effect)?; continue;},Err(key)=>key};
                if queue.plan(false)["current"]["key"]!=key {continue;}
                let mut effects=queue.apply(json!({"op":"stop"}))?;
                presentation.sync(&photos,&mut queue,&mut effects,false)?;
                sources.follow(&effects);
                emit(effects)?;
                publisher.update(&queue,true,Some("Immich access changed; reopen the album"))?;
                pending=true;
                continue;
            }
            event = photos.event() => {
                let mut effects=json!({});
                if let Some(native)=photos.apply(event) {effects["photo"]=native;}
                presentation.sync(&photos,&mut queue,&mut effects,true)?;
                sources.follow(&effects);
                stills.follow(&effects);
                let dirty=effects["dirty"]==true;
                if dirty {effects["model"]=queue.tv_model();}
                emit(effects)?;
                publisher.update(&queue,dirty,None)?;
                if dirty {pending=true;}
                continue;
            }
        };
        let (mut command, mut reply) = match message {
            Message::Image(image) => {
                publisher.image(image);
                continue;
            }
            Message::Command(command) => (command, None),
            Message::Request(command, reply) => (command, Some(reply)),
        };
        if command["op"] == "failure" && stills.failed(&command) {
            command["_live_fallback"] = json!(true);
            queue.extras_mut().insert(
                "still".into(),
                json!({"key":command["key"],"refreshing":true}),
            );
        }
        let op = command["op"].as_str().unwrap_or_default();
        let activity = (reply.is_none() && native_action(op)).then(|| command.clone());
        match op {
            "quit" => break,
            "last_key" => {
                queue
                    .extras_mut()
                    .insert("remote".into(), command["key"].take());
                publisher.update(&queue, false, None)?;
                continue;
            }
            "stream_refresh" => {
                if let Some(reply) = reply {
                    let _ = reply.send(
                        stills
                            .refresh()
                            .map(|_| json!({}))
                            .map_err(|e| e.to_string()),
                    );
                }
                continue;
            }
            "resolve_external" => {
                sources.start(photos.backend(), command);
                continue;
            }
            "cancel_external" => {
                if let Some(token) = command["token"].as_u64() {
                    sources.cancel(token);
                }
                continue;
            }
            "rpc_response" => {
                calls.finish(command);
                continue;
            }
            "prime" | "preview" | "preload" | "cache_export" | "clear_cache" | "remote" => {
                if let Some(reply) = reply
                    && let Some(effect) = calls.start(command, reply, &queue)
                {
                    emit(effect)?;
                }
                continue;
            }
            "cache_report" => {
                for key in ["cache", "cache_coverage", "cache_downloads"] {
                    if command[key].is_object() {
                        queue.extras_mut().insert(key.into(), command[key].take());
                    }
                }
                publisher.refresh_cache(&queue);
                publisher.update(&queue, false, None)?;
                continue;
            }
            "import" if importing.is_some() => {
                if let Some(reply) = reply {
                    let _ = reply.send(Err("A playlist import is already in progress.".into()));
                }
                continue;
            }
            "imported"
                if importing
                    .as_ref()
                    .is_some_and(|(key, _)| *key == command["key"]) =>
            {
                reply = importing.take().map(|(_, response)| response);
            }
            "capture" => {
                emit(json!({"capture":true}))?;
                continue;
            }
            "bind" => {
                // A new link can reuse the same private address with different DNS.
                names = tokio::task::JoinSet::new();
                web.set_verified_host(None);
                let next = command["ip"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(Ipv4Addr::LOCALHOST);
                if next != ip {
                    match web::serve(dir, next, web.clone()).await {
                        Ok((url, task)) => {
                            server.abort();
                            server = task;
                            ip = next;
                            queue.extras_mut().insert("base_url".into(), json!(&url));
                            emit(address(&url)?)?;
                        }
                        Err(error) => {
                            emit(json!({"error":error.to_string()}))?;
                            continue;
                        }
                    }
                }
                queue
                    .extras_mut()
                    .insert("hostname".into(), json!(local_name));
                publisher.update(&queue, false, None)?;
                if ip.is_private() {
                    let servers = command["dns"].take();
                    names.spawn(async move {
                        let name = lan_name::lookup(ip, &servers).await?;
                        let verified = lan_name::confirms(ip, &name, &servers).await;
                        Some((name, verified))
                    });
                }
                continue;
            }
            _ => {}
        }
        if let Some(import) = command.get("_immich_import")
            && (import["epoch"] != photos.backend().epoch()
                || import["scope"] != photos.backend().scope())
        {
            if let Some(reply) = reply {
                let _ = reply.send(Err("Immich access changed; reopen the album".into()));
            }
            continue;
        }
        let tick = op == "tick";
        let persist = matches!(op, "pause" | "stop" | "transition" | "ended" | "checkpoint");
        let result = match op {
            "checkpoint" => Ok(json!({})),
            "photo_start" | "photo" | "photo_event" => {
                presentation.command(&mut photos, &mut queue, command)
            }
            "immich_video" => presentation.video(&mut photos, &mut queue, &command),
            _ => queue.apply(command).and_then(|mut effects| {
                presentation.sync(&photos, &mut queue, &mut effects, false)?;
                Ok(effects)
            }),
        };
        match result {
            Ok(mut effects) => {
                let receipt = effects.as_object_mut().and_then(|e| e.remove("receipt"));
                if effects["import"].is_object()
                    && receipt.is_none()
                    && let Some(response) = reply.take()
                {
                    importing = Some((effects["import"]["key"].clone(), response));
                }
                if effects.get("cancelImport").is_some()
                    && let Some((_, response)) = importing.take()
                {
                    let _ = response.send(Err("Playlist import cancelled".into()));
                }
                if let Some(action) = activity {
                    web.record_activity(
                        "TV remote",
                        &action,
                        Some(receipt.as_ref().unwrap_or(&Value::Null)),
                    );
                }
                let dirty = effects["dirty"] == true;
                let save = effects["save"] == true;
                if dirty {
                    effects["model"] = queue.tv_model();
                }
                sources.follow(&effects);
                stills.follow(&effects);
                if effects["transport"]["op"] == "stop"
                    || effects["plan"]["restart"] == true
                    || effects["plan"].is_object()
                        && queue
                            .extras_mut()
                            .get("still")
                            .is_some_and(|s| s["key"] != effects["plan"]["current"]["key"])
                {
                    queue.extras_mut().remove("still");
                }
                if [
                    "model",
                    "plan",
                    "transport",
                    "import",
                    "cancelImport",
                    "photo",
                    "presentation",
                ]
                .iter()
                .any(|k| effects.get(*k).is_some())
                {
                    emit(effects)?;
                }
                let playing = publisher.update(&queue, dirty, None)?;
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(receipt.unwrap_or(Value::Null)));
                }
                pending |= !tick || playing;
                if dirty
                    || save
                    || persist
                    || (pending && checkpoint.elapsed() >= Duration::from_secs(15))
                {
                    if let Err(e) = queue.checkpoint() {
                        emit(json!({"error":format!("Saving playback: {e}")}))?;
                    }
                    checkpoint = tokio::time::Instant::now();
                    pending = false;
                }
            }
            Err(e) => {
                let error = e.to_string();
                if let Some(action) = activity {
                    web.record_activity("TV remote", &action, None);
                }
                if let Some(reply) = reply {
                    let _ = reply.send(Err(error));
                    continue;
                }
                publisher.update(&queue, false, Some(&error))?;
                emit(json!({"error":error}))?;
            }
        }
    }
    server.abort();
    let photo_result = photos.flush().await;
    queue.checkpoint()?;
    photo_result
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Bridge_run(
    mut env: JNIEnv,
    bridge: JObject,
    dir: JString,
    device: JString,
    ip: JString,
) {
    let mut start = || -> Result<()> {
        let dir: String = env.get_string(&dir)?.into();
        let device: String = env.get_string(&device)?.into();
        let ip: String = env.get_string(&ip)?.into();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(run(
            Path::new(&dir),
            serde_json::from_str(&device)?,
            ip.parse()?,
            |value| {
                // This method stays on the Java worker stack until shutdown.
                let text = env.auto_local(env.new_string(value.to_string())?);
                env.call_method(
                    &bridge,
                    "deliver",
                    "(Ljava/lang/String;)V",
                    &[JValue::Object(&text)],
                )?;
                Ok(())
            },
        ))
    };
    let result = start();
    CONTROL.lock().unwrap().take();
    if let Err(error) = result {
        let _ = env.throw_new("java/lang/IllegalStateException", error.to_string());
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Bridge_send(
    mut env: JNIEnv,
    _: JClass,
    command: JString,
) -> jboolean {
    let Ok(input) = env.get_string(&command) else {
        return 0;
    };
    let text: String = input.into();
    serde_json::from_str(&text).is_ok_and(|value| send(Message::Command(value))) as jboolean
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_lineup_tv_Bridge_image(env: JNIEnv, _: JClass, image: JByteArray) {
    if let Ok(bytes) = env.convert_byte_array(image) {
        send(Message::Image(bytes.into()));
    }
}
