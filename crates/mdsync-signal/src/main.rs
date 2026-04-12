use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use std::collections::{HashMap, HashSet};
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
    /// List contacts stored in the matrixdir contacts/ directory
    Contacts,
    /// List all rooms with stats (event count, date range, display name)
    Rooms,
    /// Show members and stats for one room (prefix-matched on room name)
    Room {
        /// Prefix of the room name (UUID or hex group key)
        name: String,
    },
    /// Print messages in a room, optionally filtered by time range
    Messages {
        /// Prefix of the room name (UUID or hex group key)
        room: String,
        /// Start: Unix ms integer or YYYY-MM-DD (UTC midnight)
        #[clap(long)]
        from: Option<String>,
        /// End: Unix ms integer or YYYY-MM-DD (UTC midnight)
        #[clap(long)]
        to: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// Event conversion
// ---------------------------------------------------------------------------

fn ext_for_content_type(ct: &str) -> &str {
    match ct {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "audio/aac" => "aac",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/webm" => "webm",
        "application/pdf" => "pdf",
        _ => "bin",
    }
}

fn msgtype_for_content_type(ct: &str) -> &str {
    if ct.starts_with("image/") {
        "m.image"
    } else if ct.starts_with("video/") {
        "m.video"
    } else if ct.starts_with("audio/") {
        "m.audio"
    } else {
        "m.file"
    }
}

/// Download all attachments from `atts` into `attachments_dir`, returning one
/// event JSON string per attachment.  Failures are logged and skipped.
async fn download_attachments(
    manager: &Manager<SqliteStore, Registered>,
    atts: &[presage::proto::AttachmentPointer],
    caption: Option<&str>,
    sender: &str,
    ts: u128,
    sender_uuid: &str,
    attachments_dir: &std::path::Path,
) -> Vec<String> {
    if atts.is_empty() {
        return vec![];
    }
    if let Err(e) = std::fs::create_dir_all(attachments_dir) {
        error!("Failed to create attachments dir: {e}");
        return vec![];
    }
    let mut events = Vec::new();
    for (idx, att) in atts.iter().enumerate() {
        let declared_size = att.size.unwrap_or(0);
        info!(
            "Downloading attachment {idx}: {} {} ({} bytes declared, cdn_id={})",
            att.content_type(),
            att.file_name(),
            declared_size,
            att.cdn_number(),
        );
        let data = {
            let mut result = Err(anyhow::anyhow!("no attempts"));
            for attempt in 1..=5 {
                match manager.get_attachment(att).await {
                    Ok(d) => { result = Ok(d); break; }
                    Err(e) => {
                        warn!("Attachment {idx} attempt {attempt}/5 failed (declared {declared_size} bytes): {e}");
                        result = Err(anyhow::anyhow!("{e:#?}"));
                        tokio::time::sleep(std::time::Duration::from_secs(2u64.pow(attempt))).await;
                    }
                }
            }
            match result {
                Ok(d) => d,
                Err(e) => { error!("Giving up on attachment {idx} ({declared_size} bytes declared): {e}"); continue; }
            }
        };
        let ct = att.content_type();
        let orig_name = att.file_name();
        // Sanitize: strip path separators from the original name
        let safe_name = orig_name.replace(['/', '\\'], "_");
        let stored_name = if std::path::Path::new(&safe_name).extension().is_some() && !safe_name.is_empty() {
            format!("{ts}-{idx}-{safe_name}")
        } else {
            let stem = if safe_name.is_empty() { "attachment".to_owned() } else { safe_name };
            format!("{ts}-{idx}-{stem}.{}", ext_for_content_type(ct))
        };
        let file_path = attachments_dir.join(&stored_name);
        info!("Saving attachment {stored_name} ({ct}, {} bytes)", data.len());
        if let Err(e) = std::fs::write(&file_path, &data) {
            error!("Failed to write attachment {stored_name}: {e}");
            continue;
        }
        let size = data.len();
        let body = if idx == 0 {
            caption.unwrap_or(&stored_name).to_owned()
        } else {
            stored_name.clone()
        };
        let event_id = format!("${}:{}:att{}", ts, sender_uuid, idx);
        let event = json!({
            "type": "m.room.message",
            "sender": sender,
            "origin_server_ts": ts,
            "event_id": event_id,
            "content": {
                "msgtype": msgtype_for_content_type(ct),
                "body": body,
                "url": format!("attachments/{stored_name}"),
                "info": { "mimetype": ct, "size": size },
            }
        });
        events.push(event.to_string() + "\n");
    }
    events
}

/// Convert a presage Content message to Matrix-compatible JSON event strings,
/// a conversation room name, and millisecond timestamps.
///
/// Returns an empty Vec for message types that should not be stored (read
/// receipts, typing indicators, call messages, etc.).
async fn content_to_event(
    content: &Content,
    phone_to_uuid: &HashMap<String, String>,
    manager: &Manager<SqliteStore, Registered>,
    attachments_dir: &std::path::Path,
) -> Vec<(String, String, u128)> {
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
                    return vec![];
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
                return vec![(event.to_string() + "\n", room, ts)];
            }

            // Attachments — download all of them
            if !msg.attachments.is_empty() {
                let jsons = download_attachments(
                    manager, &msg.attachments, msg.body.as_deref(),
                    &sender, ts, &sender_uuid, attachments_dir,
                ).await;
                return jsons.into_iter().map(|j| (j, room.clone(), ts)).collect();
            }

            // Plain text
            let Some(body) = msg.body.as_deref() else { return vec![]; };
            let event = json!({
                "type": "m.room.message",
                "sender": sender,
                "origin_server_ts": ts,
                "event_id": make_event_id(ts),
                "content": { "msgtype": "m.text", "body": body }
            });
            vec![(event.to_string() + "\n", room, ts)]
        }

        ContentBody::SynchronizeMessage(sync) => {
            let Some(sent) = sync.sent.as_ref() else { return vec![]; };
            let Some(msg) = sent.message.as_ref() else { return vec![]; };
            // Use the sync timestamp (when sent) rather than metadata timestamp
            let ts = sent.timestamp() as u128;

            let room = group_room_name(msg.group_v2.as_ref()).unwrap_or_else(|| {
                if let Some(sid) = sent.destination_service_id.as_deref() {
                    return sid.to_owned();
                }
                if let Some(e164) = sent.destination_e164.as_deref() {
                    if let Some(uuid) = phone_to_uuid.get(e164) {
                        return uuid.clone();
                    }
                }
                "unknown".to_owned()
            });

            // Outgoing reaction
            if let Some(reaction) = &msg.reaction {
                if reaction.remove() {
                    return vec![];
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
                return vec![(event.to_string() + "\n", room, ts)];
            }

            // Outgoing attachments — download all of them
            if !msg.attachments.is_empty() {
                let jsons = download_attachments(
                    manager, &msg.attachments, msg.body.as_deref(),
                    &sender, ts, &sender_uuid, attachments_dir,
                ).await;
                return jsons.into_iter().map(|j| (j, room.clone(), ts)).collect();
            }

            // Outgoing text
            let Some(body) = msg.body.as_deref() else { return vec![]; };
            let event = json!({
                "type": "m.room.message",
                "sender": sender,
                "origin_server_ts": ts,
                "event_id": make_event_id(ts),
                "content": { "msgtype": "m.text", "body": body }
            });
            vec![(event.to_string() + "\n", room, ts)]
        }

        // Skip typing indicators, read receipts, call messages, stories, etc.
        _ => vec![],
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
            error!("Failed to generate QR code: {e}");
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
        error!("Failed to save QR image: {e}");
        return;
    }

    info!("QR code saved to {}", path.display());
    if let Err(e) = std::process::Command::new("xdg-open").arg(&path).spawn() {
        warn!("Could not open image viewer: {e}");
        info!("Open {} manually to scan the QR code.", path.display());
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
            info!("Loaded existing Signal registration.");
            Ok(manager)
        }
        Err(_) => {
            info!("No Signal registration found. Linking as secondary device...");
            info!("Open Signal on your phone → Settings → Linked Devices → Link New Device");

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
                            info!("Provisioning URL: {url}");
                            show_qr(url.as_str());
                        }
                        Err(_) => warn!("Device linking was cancelled"),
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
    let room_path = base.join(matrixdir::roomname::encode(room)).join("events");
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
    info!("Exporting Signal history...");

    // Millisecond timestamp for this sync run — used to name the state file.
    let sync_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    let own_uuid = manager.registration_data().service_ids.aci.to_string();

    // Pre-load every event_id already on disk across all rooms so we can
    // skip duplicates even when room names shift between runs.
    // Skip "unknown" so that mis-routed events from a previous run are
    // re-processed and land in the correct room.
    let mut seen: HashSet<String> = HashSet::new();
    if let Ok(entries) = std::fs::read_dir(matrixdir_path) {
        for entry in entries.flatten() {
            if entry.path().is_dir() && entry.file_name() != "unknown" {
                let room = matrixdir::roomname::decode(
                    &entry.file_name().to_string_lossy(),
                );
                seen.extend(load_event_ids(matrixdir_path, &room));
            }
        }
    }
    info!("{} events already on disk, skipping duplicates.", seen.len());

    let mut total_new = 0usize;
    let mut total_state = 0usize;

    // 1:1 conversations: contact.uuid is the ACI, convert to ServiceId for Thread
    let contacts: Vec<_> = manager.store().contacts().await?.collect();

    // Build phone→uuid map for routing outgoing messages that only have destination_e164
    let phone_to_uuid: HashMap<String, String> = contacts
        .iter()
        .filter_map(|r| r.as_ref().ok())
        .filter_map(|c| c.phone_number.as_ref().map(|p| (p.to_string(), c.uuid.to_string())))
        .collect();
    for result in contacts {
        let contact = match result {
            Ok(c) => c,
            Err(e) => {
                warn!("Skipping contact: {e}");
                continue;
            }
        };
        let contact_uuid = contact.uuid.to_string();
        let room = contact_uuid.clone();

        // Write contact profile to contacts/<uuid>.json
        let phone = contact
            .phone_number
            .as_ref()
            .map(|p| p.to_string())
            .unwrap_or_default();
        let contact_json = json!({
            "uuid": contact_uuid,
            "displayname": contact.name,
            "phone_number": phone,
            "expire_timer": contact.expire_timer,
        });
        match matrixdir.write_contact(&contact_uuid, &(contact_json.to_string() + "\n")) {
            Ok(()) => {}
            Err(e) => error!("Contact write error: {e}"),
        }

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
            Err(e) => error!("State write error: {e}"),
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
            Err(e) => error!("State write error: {e}"),
        }

        let service_id: ServiceId = Aci::from_uuid_bytes(contact.uuid.into_bytes()).into();
        let thread = Thread::Contact(service_id);
        total_new += write_thread(manager, &thread, matrixdir, &mut seen, &phone_to_uuid).await;
    }

    // Group conversations
    let groups: Vec<_> = manager.store().groups().await?.collect();
    for result in groups {
        let (master_key, group) = match result {
            Ok(g) => g,
            Err(e) => {
                warn!("Skipping group: {e}");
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
            Err(e) => error!("State write error: {e}"),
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
                Err(e) => error!("State write error: {e}"),
            }
        }

        let thread = Thread::Group(master_key);
        total_new += write_thread(manager, &thread, matrixdir, &mut seen, &phone_to_uuid).await;
    }

    info!("History export complete: {total_new} new events imported, {total_state} state events written.");
    Ok(())
}

/// Returns the number of new events written.
async fn write_thread(
    manager: &Manager<SqliteStore, Registered>,
    thread: &Thread,
    matrixdir: &mut matrixdir::MatrixDirWriter,
    seen: &mut HashSet<String>,
    phone_to_uuid: &HashMap<String, String>,
) -> usize {
    // The thread tells us exactly which room these messages belong to.
    // Use it as a fallback when message-level routing fails (e.g. outgoing
    // SyncMessages that lack destination_service_id and have an e164 not in
    // the contacts store).
    let thread_room = match thread {
        Thread::Contact(service_id) => service_id.raw_uuid().to_string(),
        Thread::Group(master_key) => hex::encode(master_key),
    };

    let messages = match manager.store().messages(thread, 0..).await {
        Ok(m) => m,
        Err(e) => {
            error!("Failed to read thread {thread}: {e}");
            return 0;
        }
    };

    info!("Processing thread {thread_room}");
    let attachments_dir = matrixdir.attachment_dir(&thread_room);

    // Collect and sort chronologically before writing so that matrixdir's
    // append-to-latest-file logic groups events correctly regardless of
    // the order presage returns them.
    let mut events: Vec<(String, String, u128)> = Vec::new();
    for content in messages.filter_map(|r| r.ok()) {
        for (event, _room, ts) in
            content_to_event(&content, phone_to_uuid, manager, &attachments_dir).await
        {
            events.push((event, thread_room.clone(), ts));
        }
    }
    events.sort_unstable_by_key(|&(_, _, ts)| ts);

    let mut written = 0;
    for (event, room, ts) in events {
        let event_id = serde_json::from_str::<serde_json::Value>(&event)
            .ok()
            .and_then(|j| j["event_id"].as_str().map(str::to_owned));

        if let Some(ref id) = event_id {
            if seen.contains(id) {
                debug!("Skipping duplicate event {id}");
                continue;
            }
        }

        if let Err(e) = matrixdir.write_event(&event, room, ts) {
            error!("Write error: {e}");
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
    base_path: std::path::PathBuf,
) -> Result<()> {
    // Writer task pattern from mdsync-matrix: decouple the async event stream
    // from the synchronous matrixdir writes.
    let (tx, mut rx) = mpsc::unbounded_channel::<(String, String, u128)>();

    let writer = tokio::spawn(async move {
        while let Some((event, room, ts)) = rx.recv().await {
            if let Err(e) = matrixdir.write_event(&event, room, ts) {
                error!("Write error: {e}");
            }
        }
    });

    let phone_to_uuid: HashMap<String, String> = manager
        .store()
        .contacts()
        .await
        .unwrap_or_else(|_| Box::new(std::iter::empty()))
        .filter_map(|r| r.ok())
        .filter_map(|c| c.phone_number.as_ref().map(|p| (p.to_string(), c.uuid.to_string())))
        .collect();

    info!("Receiving messages (Ctrl+C to stop)...");

    let messages = manager.receive_messages().await?;
    pin_mut!(messages);

    tokio::select! {
        _ = async {
            while let Some(received) = messages.next().await {
                match received {
                    Received::Content(content) => {
                        // Derive the room to compute the correct attachments dir.
                        // For incoming DataMessage the room is sender UUID or group key;
                        // for outgoing SyncMessage we use sender UUID as a fallback since
                        // thread_room isn't known here.
                        let room = match &content.body {
                            ContentBody::DataMessage(msg) => group_room_name(msg.group_v2.as_ref())
                                .unwrap_or_else(|| content.metadata.sender.raw_uuid().to_string()),
                            ContentBody::SynchronizeMessage(sync) => sync
                                .sent.as_ref()
                                .and_then(|s| s.message.as_ref())
                                .and_then(|m| group_room_name(m.group_v2.as_ref()))
                                .unwrap_or_else(|| content.metadata.sender.raw_uuid().to_string()),
                            _ => content.metadata.sender.raw_uuid().to_string(),
                        };
                        let att_dir = base_path
                            .join(matrixdir::roomname::encode(&room))
                            .join("attachments");
                        let triples = content_to_event(&content, &phone_to_uuid, &manager, &att_dir).await;
                        for triple in triples {
                            info!("Event in room {}", triple.1);
                            let _ = tx.send(triple);
                        }
                    }
                    Received::QueueEmpty => info!("Queue empty, now receiving live."),
                    Received::Contacts => info!("Contacts synchronized."),
                }
            }
        } => {}
        _ = tokio::signal::ctrl_c() => {
            info!("Shutting down...");
        }
    }

    drop(tx);
    writer.await.unwrap();
    Ok(())
}

// ---------------------------------------------------------------------------
// Inspect helpers
// ---------------------------------------------------------------------------

/// Parse a timestamp string: bare integer → Unix ms, "YYYY-MM-DD" → UTC midnight ms.
fn parse_ts(s: &str) -> Result<u128> {
    if let Ok(ms) = s.parse::<u128>() {
        return Ok(ms);
    }
    // Accept YYYY-MM-DD
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 3 {
        if let (Ok(y), Ok(m), Ok(d)) = (
            parts[0].parse::<u128>(),
            parts[1].parse::<u128>(),
            parts[2].parse::<u128>(),
        ) {
            // Days since epoch: use a simple formula (no leap-second awareness needed here)
            let months = [0u128, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
            if m >= 1 && m <= 12 && d >= 1 {
                let year = y;
                let leap_days = (year - 1) / 4 - (year - 1) / 100 + (year - 1) / 400;
                let leap_this = if m > 2 && (year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)) { 1 } else { 0 };
                let days = (year - 1970) * 365 + leap_days - 477 /* leap days 1970 baseline */ + months[(m - 1) as usize] + leap_this + (d - 1);
                return Ok(days * 86_400_000);
            }
        }
    }
    bail!("Cannot parse timestamp {:?}; expected Unix ms or YYYY-MM-DD", s)
}

/// Format a Unix millisecond timestamp as "YYYY-MM-DD HH:MM:SS".
fn format_ts(ms: u128) -> String {
    let secs = ms / 1000;
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    let days = secs / 86400;
    // Gregorian calendar computation
    let mut year = 1970u128;
    let mut rem = days;
    loop {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days_in_year = if leap { 366 } else { 365 };
        if rem < days_in_year { break; }
        rem -= days_in_year;
        year += 1;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days: [u128; 12] = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 1u128;
    for &md in &month_days {
        if rem < md { break; }
        rem -= md;
        month += 1;
    }
    let day = rem + 1;
    format!("{year:04}-{month:02}-{day:02} {h:02}:{m:02}:{s:02}")
}

/// Resolve a room by prefix match. Errors if 0 or >1 rooms match.
fn resolve_room(matrixdir: &matrixdir::MatrixDirReader, prefix: &str) -> Result<String> {
    let matches: Vec<String> = matrixdir
        .rooms()
        .into_iter()
        .map(|r| r.name())
        .filter(|n| n.starts_with(prefix))
        .collect();
    match matches.len() {
        0 => bail!("No room matches prefix {:?}", prefix),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => bail!("Ambiguous prefix {:?} matches: {}", prefix, matches.join(", ")),
    }
}

/// Build a UUID→displayname map from state events and the contacts/ directory.
fn display_name_map(
    state_events: &[String],
    matrixdir: &matrixdir::MatrixDirReader,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    // Load from contacts/ first (lower priority; state events can override)
    for uuid in matrixdir.contact_uuids() {
        if let Ok(json) = matrixdir.read_contact(&uuid) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                if let Some(name) = v["displayname"].as_str() {
                    map.insert(uuid, name.to_owned());
                }
            }
        }
    }
    // Override with displaynames from m.room.member state events
    for line in state_events {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            if v["type"] == "m.room.member" {
                if let (Some(state_key), Some(name)) = (
                    v["state_key"].as_str(),
                    v["content"]["displayname"].as_str(),
                ) {
                    // state_key is "@<uuid>:signal"
                    let uuid = state_key
                        .trim_start_matches('@')
                        .split(':')
                        .next()
                        .unwrap_or(state_key);
                    if !name.is_empty() {
                        map.insert(uuid.to_owned(), name.to_owned());
                    }
                }
            }
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Inspect commands (read-only, no presage connection)
// ---------------------------------------------------------------------------

fn cmd_contacts(matrixdir: &matrixdir::MatrixDirReader) -> Result<()> {
    let mut uuids = matrixdir.contact_uuids();
    uuids.sort();
    if uuids.is_empty() {
        println!("No contacts found. Run 'sync' first.");
        return Ok(());
    }
    println!("{:<38}  {:<30}  {:<18}  expire_timer", "UUID", "displayname", "phone");
    println!("{}", "-".repeat(100));
    for uuid in uuids {
        let json = matrixdir.read_contact(&uuid).unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
        println!(
            "{:<38}  {:<30}  {:<18}  {}",
            uuid,
            v["displayname"].as_str().unwrap_or(""),
            v["phone_number"].as_str().unwrap_or(""),
            v["expire_timer"].as_u64().unwrap_or(0),
        );
    }
    Ok(())
}

/// Return the best human-readable name for a room.
/// For groups: the `m.room.name` state event.
/// For 1:1s (room name is a UUID): the contact's displayname from contacts/.
fn room_display_name(room_name: &str, state: &[String], matrixdir: &matrixdir::MatrixDirReader) -> String {
    // Groups have an explicit m.room.name
    if let Some(name) = state
        .iter()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "m.room.name")
        .filter_map(|v| v["content"]["name"].as_str().map(str::to_owned))
        .last()
    {
        return name;
    }
    // 1:1: room name is the contact UUID
    if let Ok(json) = matrixdir.read_contact(room_name) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
            if let Some(name) = v["displayname"].as_str() {
                if !name.is_empty() {
                    return name.to_owned();
                }
            }
        }
    }
    String::new()
}

fn cmd_rooms(matrixdir: &matrixdir::MatrixDirReader) -> Result<()> {
    let mut rooms = matrixdir.rooms();
    rooms.sort_by_key(|r| r.name());
    if rooms.is_empty() {
        println!("No rooms found. Run 'sync' first.");
        return Ok(());
    }
    println!(
        "{:<40}  {:<30}  {:>7}  {:>7}  {}",
        "room-id", "display-name", "members", "events", "first-date"
    );
    println!("{}", "-".repeat(110));
    for room in rooms {
        let name = room.name();
        let state = room.state_events();

        let display_name = room_display_name(&name, &state, matrixdir);

        // Count members from m.room.member (join)
        let members = state
            .iter()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["type"] == "m.room.member" && v["content"]["membership"] == "join")
            .count();

        // Scan events for count and first timestamp
        let mut event_count = 0usize;
        let mut first_ts: Option<u128> = None;
        for item in room.messages(false).flatten() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&item) {
                if let Some(ts) = v["origin_server_ts"].as_u64() {
                    let ts = ts as u128;
                    first_ts = Some(first_ts.map_or(ts, |f: u128| f.min(ts)));
                }
            }
            event_count += 1;
        }

        let first_date = first_ts
            .map(|ts| format_ts(ts)[..10].to_owned())
            .unwrap_or_default();

        // Truncate room name for display
        let name_display = if name.len() > 40 { &name[..40] } else { &name };
        let display_trunc = if display_name.len() > 30 { &display_name[..30] } else { &display_name };

        println!(
            "{:<40}  {:<30}  {:>7}  {:>7}  {}",
            name_display, display_trunc, members, event_count, first_date
        );
    }
    Ok(())
}

fn cmd_room(matrixdir: &matrixdir::MatrixDirReader, prefix: &str) -> Result<()> {
    let room_name = resolve_room(matrixdir, prefix)?;
    let room = matrixdir.rooms().into_iter().find(|r| r.name() == room_name).unwrap();
    let state = room.state_events();
    let names = display_name_map(&state, matrixdir);

    let display_name = room_display_name(&room_name, &state, matrixdir);

    println!("Room: {}", room_name);
    if !display_name.is_empty() {
        println!("Name: {}", display_name);
    }

    // Members
    let members: Vec<_> = state
        .iter()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "m.room.member" && v["content"]["membership"] == "join")
        .filter_map(|v| v["state_key"].as_str().map(str::to_owned))
        .collect();

    println!("\nMembers ({}):", members.len());
    for state_key in &members {
        let uuid = state_key.trim_start_matches('@').split(':').next().unwrap_or(state_key);
        let display = names.get(uuid).map(String::as_str).unwrap_or(uuid);
        println!("  {} ({})", display, uuid);
    }

    // Stats
    let mut event_count = 0usize;
    let mut first_ts: Option<u128> = None;
    let mut last_ts: Option<u128> = None;
    let mut per_sender: HashMap<String, usize> = HashMap::new();

    for item in room.messages(false).flatten() {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&item) {
            if let Some(ts) = v["origin_server_ts"].as_u64() {
                let ts = ts as u128;
                first_ts = Some(first_ts.map_or(ts, |f: u128| f.min(ts)));
                last_ts = Some(last_ts.map_or(ts, |l: u128| l.max(ts)));
            }
            if let Some(sender) = v["sender"].as_str() {
                *per_sender.entry(sender.to_owned()).or_default() += 1;
            }
        }
        event_count += 1;
    }

    println!("\nStats:");
    println!("  Events:     {}", event_count);
    if let (Some(f), Some(l)) = (first_ts, last_ts) {
        println!("  First:      {}", format_ts(f));
        println!("  Last:       {}", format_ts(l));
    }

    if !per_sender.is_empty() {
        println!("\nMessages by sender:");
        let mut senders: Vec<_> = per_sender.iter().collect();
        senders.sort_by(|a, b| b.1.cmp(a.1));
        for (sender, count) in senders {
            let uuid = sender.trim_start_matches('@').split(':').next().unwrap_or(sender);
            let display = names.get(uuid).map(String::as_str).unwrap_or(uuid);
            println!("  {:>5}  {}", count, display);
        }
    }
    Ok(())
}

fn cmd_messages(
    matrixdir: &matrixdir::MatrixDirReader,
    prefix: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<()> {
    let room_name = resolve_room(matrixdir, prefix)?;
    let room = matrixdir.rooms().into_iter().find(|r| r.name() == room_name).unwrap();
    let state = room.state_events();
    let names = display_name_map(&state, matrixdir);

    let from_ts = from.map(parse_ts).transpose()?;
    let to_ts = to.map(parse_ts).transpose()?;

    let mut events: Vec<(u128, serde_json::Value)> = room
        .messages(false)
        .flatten()
        .filter_map(|item| serde_json::from_str::<serde_json::Value>(&item).ok())
        .filter_map(|v| {
            let ts = v["origin_server_ts"].as_u64().map(|t| t as u128)?;
            Some((ts, v))
        })
        .filter(|(ts, _)| from_ts.map_or(true, |f| *ts >= f) && to_ts.map_or(true, |t| *ts < t))
        .collect();
    events.sort_unstable_by_key(|(ts, _)| *ts);

    for (ts, v) in events {
        let sender = v["sender"].as_str().unwrap_or("");
        let uuid = sender.trim_start_matches('@').split(':').next().unwrap_or(sender);
        let display = names.get(uuid).map(String::as_str).unwrap_or(uuid);
        let ts_str = format_ts(ts);

        let content = match v["type"].as_str() {
            Some("m.room.message") => {
                let body = v["content"]["body"].as_str().unwrap_or("");
                if body.len() > 120 {
                    format!("{}…", &body[..120])
                } else {
                    body.to_owned()
                }
            }
            Some("m.reaction") => {
                let emoji = v["content"]["m.relates_to"]["key"].as_str().unwrap_or("?");
                format!("reacted with {}", emoji)
            }
            Some(t) => t.to_owned(),
            None => continue,
        };

        println!("{}  {:<25}  {}", ts_str, display, content);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    env_logger::Builder::from_default_env()
        .filter_level(if cli.verbose { log::LevelFilter::Debug } else { log::LevelFilter::Info })
        .init();

    // Inspect subcommands only need a reader — no lock, no presage connection.
    match &cli.command {
        Command::Contacts => {
            let md = matrixdir::MatrixDir::new_reader(cli.path.clone())
                .context("Failed to open matrixdir")?;
            return cmd_contacts(&md);
        }
        Command::Rooms => {
            let md = matrixdir::MatrixDir::new_reader(cli.path.clone())
                .context("Failed to open matrixdir")?;
            return cmd_rooms(&md);
        }
        Command::Room { name } => {
            let md = matrixdir::MatrixDir::new_reader(cli.path.clone())
                .context("Failed to open matrixdir")?;
            return cmd_room(&md, name);
        }
        Command::Messages { room, from, to } => {
            let md = matrixdir::MatrixDir::new_reader(cli.path.clone())
                .context("Failed to open matrixdir")?;
            return cmd_messages(&md, room, from.as_deref(), to.as_deref());
        }
        _ => {}
    }

    std::fs::create_dir_all(&cli.path).context("Failed to create output directory")?;
    let mut matrixdir =
        matrixdir::MatrixDir::new_writer(cli.path.clone()).context("Failed to open matrixdir")?;

    let manager = open_or_link_manager(&cli).await?;

    match cli.command {
        Command::Sync => export_history(&manager, &cli.path, &mut matrixdir).await?,
        Command::Follow => receive_live(manager, matrixdir, cli.path.clone()).await?,
        _ => unreachable!(),
    }

    Ok(())
}
