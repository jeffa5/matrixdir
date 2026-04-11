use anyhow::{Context, Result};
use std::collections::HashSet;
use qrcode::QrCode;
use image::Luma;
use clap::{Parser, Subcommand};
use futures::{pin_mut, StreamExt};
use presage::{
    libsignal_service::{
        configuration::SignalServers,
        content::{Content, ContentBody},
        proto::GroupContextV2,
        protocol::{Aci, ServiceId},
    },
    manager::Registered,
    model::messages::Received,
    store::{ContentsStore, Thread},
    Manager,
};
use presage_store_sqlite::{OnNewIdentity, SqliteStore};
use serde_json::json;
use std::path::PathBuf;
use futures::channel::oneshot;
use tokio::sync::mpsc;

#[derive(Parser, Debug)]
#[clap(about = "Sync Signal messages to matrixdir format")]
struct Cli {
    /// Path to root the matrixdir output at
    #[clap(short, long, default_value = "mdsync-signal")]
    path: PathBuf,

    /// Path to the presage SQLite state database
    #[clap(short, long, default_value = "signal.db3")]
    db: PathBuf,

    /// Device name shown in Signal's linked-devices list
    #[clap(long, default_value = "mdsync-signal")]
    device_name: String,

    /// Enable verbose logging
    #[clap(short, long)]
    verbose: bool,

    #[clap(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Export all stored history from the presage database, then exit
    Sync,
    /// Connect to Signal and write incoming messages as they arrive
    Follow,
}

// ---------------------------------------------------------------------------
// Event conversion
// ---------------------------------------------------------------------------

/// Convert a presage Content message to a Matrix-compatible JSON event string,
/// a conversation room name, and a millisecond timestamp.
///
/// Returns None for message types that should not be stored (read receipts,
/// typing indicators, call messages, etc.).
fn content_to_event(content: &Content) -> Option<(String, String, u128)> {
    let sender_uuid = content.metadata.sender.raw_uuid().to_string();
    let sender = format!("@{}:signal", sender_uuid);
    let ts = content.metadata.timestamp as u128;
    // Use $<ts>:<sender_uuid> for all message event_ids so that reaction
    // relates_to can always reconstruct the target id from (target_ts, target_aci).
    let make_event_id = |ts: u128| -> String {
        format!("${}:{}", ts, sender_uuid)
    };

    // Stable reaction event_id: derived from (sender, target_ts, emoji) so the
    // DataMessage echo and the SynchronizeMessage::Sent copy produce the same ID
    // and get deduplicated.
    let reaction_event_id = |target_ts: u64, emoji: &str| -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        sender_uuid.hash(&mut h);
        target_ts.hash(&mut h);
        emoji.hash(&mut h);
        format!("$reaction:{:016x}", h.finish())
    };

    // Reconstruct the relates_to event_id from (target_ts, target_author_aci).
    // When target_author_aci is empty (Note to Self), the target must have been
    // sent by ourselves, so use sender_uuid as the author.
    let reaction_target_id = |target_ts: u64, target_aci: &str| -> String {
        let author = if target_aci.is_empty() { sender_uuid.as_str() } else { target_aci };
        format!("${}:{}", target_ts, author)
    };

    match &content.body {
        ContentBody::DataMessage(msg) => {
            let room = group_room_name(msg.group_v2.as_ref())
                .unwrap_or_else(|| sender_uuid.clone());

            // Reaction (skip removals — they don't map cleanly to Matrix redactions here)
            if let Some(reaction) = &msg.reaction {
                if reaction.remove() {
                    return None;
                }
                let event = json!({
                    "type": "m.reaction",
                    "sender": sender,
                    "origin_server_ts": ts,
                    "event_id": reaction_event_id(reaction.target_sent_timestamp(), reaction.emoji()),
                    "content": {
                        "m.relates_to": {
                            "rel_type": "m.annotation",
                            "event_id": reaction_target_id(
                                reaction.target_sent_timestamp(),
                                reaction.target_author_aci(),
                            ),
                            "key": reaction.emoji(),
                        }
                    }
                });
                return Some((event.to_string() + "\n", room, ts));
            }

            // Attachment (first one; body becomes the caption if present)
            if let Some(att) = msg.attachments.first() {
                let msgtype = if att.content_type().starts_with("image/") {
                    "m.image"
                } else {
                    "m.file"
                };
                let body = msg
                    .body
                    .as_deref()
                    .unwrap_or_else(|| att.file_name());
                let event = json!({
                    "type": "m.room.message",
                    "sender": sender,
                    "origin_server_ts": ts,
                    "event_id": make_event_id(ts),
                    "content": { "msgtype": msgtype, "body": body }
                });
                return Some((event.to_string() + "\n", room, ts));
            }

            // Plain text
            let body = msg.body.as_deref()?;
            let event = json!({
                "type": "m.room.message",
                "sender": sender,
                "origin_server_ts": ts,
                "event_id": make_event_id(ts),
                "content": { "msgtype": "m.text", "body": body }
            });
            Some((event.to_string() + "\n", room, ts))
        }

        ContentBody::SynchronizeMessage(sync) => {
            let sent = sync.sent.as_ref()?;
            let msg = sent.message.as_ref()?;
            // Use the sync timestamp (when sent) rather than metadata timestamp
            let ts = sent.timestamp() as u128;

            let room = group_room_name(msg.group_v2.as_ref()).unwrap_or_else(|| {
                sent.destination_service_id
                    .as_deref()
                    .unwrap_or("unknown")
                    .to_owned()
            });

            // Outgoing reaction
            if let Some(reaction) = &msg.reaction {
                if reaction.remove() {
                    return None;
                }
                let event = json!({
                    "type": "m.reaction",
                    "sender": sender,
                    "origin_server_ts": ts,
                    "event_id": reaction_event_id(reaction.target_sent_timestamp(), reaction.emoji()),
                    "content": {
                        "m.relates_to": {
                            "rel_type": "m.annotation",
                            "event_id": reaction_target_id(
                                reaction.target_sent_timestamp(),
                                reaction.target_author_aci(),
                            ),
                            "key": reaction.emoji(),
                        }
                    }
                });
                return Some((event.to_string() + "\n", room, ts));
            }

            // Outgoing attachment
            if let Some(att) = msg.attachments.first() {
                let msgtype = if att.content_type().starts_with("image/") {
                    "m.image"
                } else {
                    "m.file"
                };
                let body = msg
                    .body
                    .as_deref()
                    .unwrap_or_else(|| att.file_name());
                let event = json!({
                    "type": "m.room.message",
                    "sender": sender,
                    "origin_server_ts": ts,
                    "event_id": make_event_id(ts),
                    "content": { "msgtype": msgtype, "body": body }
                });
                return Some((event.to_string() + "\n", room, ts));
            }

            // Outgoing text
            let body = msg.body.as_deref()?;
            let event = json!({
                "type": "m.room.message",
                "sender": sender,
                "origin_server_ts": ts,
                "event_id": make_event_id(ts),
                "content": { "msgtype": "m.text", "body": body }
            });
            Some((event.to_string() + "\n", room, ts))
        }

        // Skip typing indicators, read receipts, call messages, stories, etc.
        _ => None,
    }
}

/// Returns the hex-encoded group master key to use as the room name, or None
/// for 1:1 conversations.
fn group_room_name(group: Option<&GroupContextV2>) -> Option<String> {
    let key = group?.master_key.as_ref()?;
    Some(hex::encode(key))
}

// ---------------------------------------------------------------------------
// QR code rendering
// ---------------------------------------------------------------------------

/// Save the QR code as a PNG and open it with xdg-open.
fn show_qr(data: &str) {
    let code = match QrCode::new(data.as_bytes()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to generate QR code: {e}");
            return;
        }
    };

    let image = code
        .render::<Luma<u8>>()
        .quiet_zone(true)
        .module_dimensions(8, 8)
        .build();

    let path = std::env::temp_dir().join("mdsync-signal-qr.png");
    if let Err(e) = image.save(&path) {
        eprintln!("Failed to save QR image: {e}");
        return;
    }

    eprintln!("QR code saved to {}", path.display());
    if let Err(e) = std::process::Command::new("xdg-open").arg(&path).spawn() {
        eprintln!("Could not open image viewer: {e}");
        eprintln!("Open {} manually to scan the QR code.", path.display());
    }
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

async fn open_store(db: &PathBuf) -> Result<SqliteStore> {
    if let Some(parent) = db.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).context("Failed to create database directory")?;
        }
    }
    let db_str = db.to_str().context("Database path is not valid UTF-8")?;
    SqliteStore::open_with_passphrase(db_str, None::<&str>, OnNewIdentity::Trust)
        .await
        .context("Failed to open Signal store")
}

async fn open_or_link_manager(cli: &Cli) -> Result<Manager<SqliteStore, Registered>> {
    let store = open_store(&cli.db).await?;

    // Try loading an existing registration first; if the store is empty, link.
    match Manager::load_registered(store).await {
        Ok(manager) => {
            eprintln!("Loaded existing Signal registration.");
            Ok(manager)
        }
        Err(_) => {
            eprintln!("No Signal registration found. Linking as secondary device...");
            eprintln!("Open Signal on your phone → Settings → Linked Devices → Link New Device");

            let store = open_store(&cli.db).await?;
            let (tx, rx) = oneshot::channel();
            let device_name = cli.device_name.clone();

            let (result, _) = futures::future::join(
                Manager::link_secondary_device(
                    store,
                    SignalServers::Production,
                    device_name,
                    tx,
                ),
                async move {
                    match rx.await {
                        Ok(url) => {
                            eprintln!("Provisioning URL: {url}");
                            show_qr(url.as_str());
                        }
                        Err(_) => eprintln!("Device linking was cancelled"),
                    }
                },
            )
            .await;

            result.context("Failed to link as secondary device")
        }
    }
}

// ---------------------------------------------------------------------------
// History export
// ---------------------------------------------------------------------------

/// Read every `event_id` already written to disk for `room`.
/// Used by `--history` to skip events that are already present.
fn load_event_ids(base: &std::path::Path, room: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    let room_path = base.join(matrixdir::roomname::encode(room));
    let Ok(entries) = std::fs::read_dir(&room_path) else {
        return ids;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in content.lines() {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(line) {
                if let Some(id) = json["event_id"].as_str() {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
    ids
}

async fn export_history(
    manager: &Manager<SqliteStore, Registered>,
    matrixdir_path: &std::path::Path,
    matrixdir: &mut matrixdir::MatrixDirWriter,
) -> Result<()> {
    eprintln!("Exporting Signal history...");

    // Millisecond timestamp for this sync run — used to name the state file.
    let sync_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    let own_uuid = manager.registration_data().service_ids.aci.to_string();

    // Pre-load every event_id already on disk across all rooms so we can
    // skip duplicates even when room names shift between runs.
    let mut seen: HashSet<String> = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(matrixdir_path) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let room = matrixdir::roomname::decode(
                    &entry.file_name().to_string_lossy(),
                );
                seen.extend(load_event_ids(matrixdir_path, &room));
            }
        }
    }
    eprintln!("{} events already on disk, skipping duplicates.", seen.len());

    let mut total_new = 0usize;
    let mut total_state = 0usize;

    // 1:1 conversations: contact.uuid is the ACI, convert to ServiceId for Thread
    let contacts: Vec<_> = manager.store().contacts().await?.collect();
    for result in contacts {
        let contact = match result {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Skipping contact: {e}");
                continue;
            }
        };
        let contact_uuid = contact.uuid.to_string();
        let room = contact_uuid.clone();

        // m.room.member for the contact
        let member_event = json!({
            "type": "m.room.member",
            "sender": format!("@{}:signal", contact_uuid),
            "state_key": format!("@{}:signal", contact_uuid),
            "origin_server_ts": sync_ts,
            "event_id": format!("$member:{}", contact_uuid),
            "content": {
                "membership": "join",
                "displayname": contact.name,
            }
        });
        match matrixdir.write_state_event(&(member_event.to_string() + "\n"), room.clone(), sync_ts) {
            Ok(()) => total_state += 1,
            Err(e) => eprintln!("State write error: {e}"),
        }

        // m.room.member for ourselves in this 1:1 room
        let self_event = json!({
            "type": "m.room.member",
            "sender": format!("@{}:signal", own_uuid),
            "state_key": format!("@{}:signal", own_uuid),
            "origin_server_ts": sync_ts,
            "event_id": format!("$member:self:{}", contact_uuid),
            "content": { "membership": "join" }
        });
        match matrixdir.write_state_event(&(self_event.to_string() + "\n"), room.clone(), sync_ts) {
            Ok(()) => total_state += 1,
            Err(e) => eprintln!("State write error: {e}"),
        }

        let service_id: ServiceId = Aci::from_uuid_bytes(contact.uuid.into_bytes()).into();
        let thread = Thread::Contact(service_id);
        total_new += write_thread(manager, &thread, matrixdir, &mut seen).await;
    }

    // Group conversations
    let groups: Vec<_> = manager.store().groups().await?.collect();
    for result in groups {
        let (master_key, group) = match result {
            Ok(g) => g,
            Err(e) => {
                eprintln!("Skipping group: {e}");
                continue;
            }
        };
        let room = hex::encode(master_key);

        // m.room.name
        let name_event = json!({
            "type": "m.room.name",
            "sender": format!("@{}:signal", own_uuid),
            "state_key": "",
            "origin_server_ts": sync_ts,
            "event_id": format!("$name:{}", room),
            "content": { "name": group.title }
        });
        match matrixdir.write_state_event(&(name_event.to_string() + "\n"), room.clone(), sync_ts) {
            Ok(()) => total_state += 1,
            Err(e) => eprintln!("State write error: {e}"),
        }

        // m.room.member for each group member
        for member in &group.members {
            let member_uuid = member.aci.service_id_string();
            let member_event = json!({
                "type": "m.room.member",
                "sender": format!("@{}:signal", member_uuid),
                "state_key": format!("@{}:signal", member_uuid),
                "origin_server_ts": sync_ts,
                "event_id": format!("$member:{}:{}", room, member_uuid),
                "content": { "membership": "join" }
            });
            match matrixdir.write_state_event(&(member_event.to_string() + "\n"), room.clone(), sync_ts) {
                Ok(()) => total_state += 1,
                Err(e) => eprintln!("State write error: {e}"),
            }
        }

        let thread = Thread::Group(master_key);
        total_new += write_thread(manager, &thread, matrixdir, &mut seen).await;
    }

    eprintln!("History export complete: {total_new} new events imported, {total_state} state events written.");
    Ok(())
}

/// Returns the number of new events written.
async fn write_thread(
    manager: &Manager<SqliteStore, Registered>,
    thread: &Thread,
    matrixdir: &mut matrixdir::MatrixDirWriter,
    seen: &mut HashSet<String>,
) -> usize {
    let messages = match manager.store().messages(thread, 0..).await {
        Ok(m) => m,
        Err(e) => {
            eprintln!("Failed to read thread {thread}: {e}");
            return 0;
        }
    };

    // Collect and sort chronologically before writing so that matrixdir's
    // append-to-latest-file logic groups events correctly regardless of
    // the order presage returns them.
    let mut events: Vec<(String, String, u128)> = messages
        .filter_map(|r| r.ok())
        .filter_map(|content| content_to_event(&content))
        .collect();
    events.sort_unstable_by_key(|&(_, _, ts)| ts);

    let mut written = 0;
    for (event, room, ts) in events {
        let event_id = serde_json::from_str::<serde_json::Value>(&event)
            .ok()
            .and_then(|j| j["event_id"].as_str().map(str::to_owned));

        if let Some(ref id) = event_id {
            if seen.contains(id) {
                continue;
            }
        }

        if let Err(e) = matrixdir.write_event(&event, room, ts) {
            eprintln!("Write error: {e}");
        } else {
            written += 1;
            if let Some(id) = event_id {
                seen.insert(id);
            }
        }
    }
    written
}

// ---------------------------------------------------------------------------
// Live receive
// ---------------------------------------------------------------------------

async fn receive_live(
    mut manager: Manager<SqliteStore, Registered>,
    mut matrixdir: matrixdir::MatrixDirWriter,
) -> Result<()> {
    // Writer task pattern from mdsync-matrix: decouple the async event stream
    // from the synchronous matrixdir writes.
    let (tx, mut rx) = mpsc::unbounded_channel::<(String, String, u128)>();

    let writer = tokio::spawn(async move {
        while let Some((event, room, ts)) = rx.recv().await {
            if let Err(e) = matrixdir.write_event(&event, room, ts) {
                eprintln!("Write error: {e}");
            }
        }
    });

    eprintln!("Receiving messages (Ctrl+C to stop)...");

    let messages = manager.receive_messages().await?;
    pin_mut!(messages);

    tokio::select! {
        _ = async {
            while let Some(received) = messages.next().await {
                match received {
                    Received::Content(content) => {
                        if let Some(triple) = content_to_event(&content) {
                            eprintln!("Event in {}", triple.1);
                            let _ = tx.send(triple);
                        }
                    }
                    Received::QueueEmpty => eprintln!("Queue empty, now receiving live."),
                    Received::Contacts => eprintln!("Contacts synchronized."),
                }
            }
        } => {}
        _ = tokio::signal::ctrl_c() => {
            eprintln!("\nShutting down...");
        }
    }

    drop(tx);
    writer.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.verbose {
        tracing_subscriber::fmt::init();
    }

    std::fs::create_dir_all(&cli.path).context("Failed to create output directory")?;
    let mut matrixdir =
        matrixdir::MatrixDir::new_writer(cli.path.clone()).context("Failed to open matrixdir")?;

    let manager = open_or_link_manager(&cli).await?;

    match cli.command {
        Command::Sync => export_history(&manager, &cli.path, &mut matrixdir).await?,
        Command::Follow => receive_live(manager, matrixdir).await?,
    }

    Ok(())
}
