use matrix_sdk::{
    deserialized_responses::TimelineEvent, ruma::events::AnySyncTimelineEvent, LoopCtrl,
};
use std::{io::Write, path::PathBuf};
use tokio::sync::mpsc;

use anyhow::Result;
use clap::Parser;
use futures_util::stream::StreamExt;
use matrix_sdk::{
    config::SyncSettings,
    deserialized_responses::EncryptionInfo,
    encryption::verification::{
        format_emojis, Emoji, SasState, SasVerification, Verification, VerificationRequest,
        VerificationRequestState,
    },
    ruma::{
        events::{
            key::verification::request::ToDeviceKeyVerificationRequestEvent,
            room::message::{MessageType, OriginalSyncRoomMessageEvent, SyncRoomMessageEvent},
        },
        UserId,
    },
    Client, Room,
};
use url::Url;

async fn wait_for_confirmation(sas: SasVerification, emoji: [Emoji; 7]) {
    println!("\nDo the emojis match: \n{}", format_emojis(emoji));
    print!("Confirm with `yes` or cancel with `no`: ");
    std::io::stdout()
        .flush()
        .expect("We should be able to flush stdout");

    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .expect("error: unable to read user input");

    match input.trim().to_lowercase().as_ref() {
        "yes" | "true" | "ok" => sas.confirm().await.unwrap(),
        _ => sas.cancel().await.unwrap(),
    }
}

async fn sas_verification_handler(client: Client, sas: SasVerification) {
    println!(
        "Starting verification with {} {}",
        &sas.other_device().user_id(),
        &sas.other_device().device_id()
    );
    sas.accept().await.unwrap();

    let mut stream = sas.changes();

    while let Some(state) = stream.next().await {
        match state {
            SasState::KeysExchanged {
                emojis,
                decimals: _,
            } => {
                tokio::spawn(wait_for_confirmation(
                    sas.clone(),
                    emojis
                        .expect("We only support verifications using emojis")
                        .emojis,
                ));
            }
            SasState::Done { .. } => {
                let device = sas.other_device();

                println!(
                    "Successfully verified device {} {} {:?}",
                    device.user_id(),
                    device.device_id(),
                    device.local_trust_state()
                );

                break;
            }
            SasState::Cancelled(cancel_info) => {
                println!(
                    "The verification has been cancelled, reason: {}",
                    cancel_info.reason()
                );

                break;
            }
            SasState::Created { .. }
            | SasState::Started { .. }
            | SasState::Accepted { .. }
            | SasState::Confirmed => (),
        }
    }
}

async fn request_verification_handler(client: Client, request: VerificationRequest) {
    println!(
        "Accepting verification request from {}",
        request.other_user_id(),
    );
    request
        .accept()
        .await
        .expect("Can't accept verification request");

    let mut stream = request.changes();

    while let Some(state) = stream.next().await {
        match state {
            VerificationRequestState::Created { .. }
            | VerificationRequestState::Requested { .. }
            | VerificationRequestState::Ready { .. } => (),
            VerificationRequestState::Transitioned { verification } => {
                // We only support SAS verification.
                if let Verification::SasV1(s) = verification {
                    tokio::spawn(sas_verification_handler(client, s));
                    break;
                }
            }
            VerificationRequestState::Done | VerificationRequestState::Cancelled(_) => break,
        }
    }
}

async fn sync(client: Client, mut matrixdir: matrixdir::MatrixDirWriter) -> matrix_sdk::Result<()> {
    client.add_event_handler(
        |ev: ToDeviceKeyVerificationRequestEvent, client: Client| async move {
            eprintln!("got ToDeviceKeyVerificationRequestEvent");
            let request = client
                .encryption()
                .get_verification_request(&ev.sender, &ev.content.transaction_id)
                .await
                .expect("Request object wasn't created");

            tokio::spawn(request_verification_handler(client, request));
        },
    );

    client.add_event_handler(
        |ev: OriginalSyncRoomMessageEvent, client: Client| async move {
            eprintln!("got OriginalSyncRoomMessageEvent");
            if let MessageType::VerificationRequest(_) = &ev.content.msgtype {
                let request = client
                    .encryption()
                    .get_verification_request(&ev.sender, &ev.event_id)
                    .await
                    .expect("Request object wasn't created");

                tokio::spawn(request_verification_handler(client, request));
            }
        },
    );

    let (tx, mut rx) = mpsc::unbounded_channel();

    client.add_event_handler(|event: AnySyncTimelineEvent, room: Room| async move {
        // let event_json = serde_json::to_string(&event).unwrap();
        let event_json = format!("{event:?}");
        let room_name = room.name().unwrap_or_else(|| "no room name".to_owned());
        // let timestamp = event.timestamp();
        let timestamp = u128::from(event.origin_server_ts().get());

        // eprintln!("Writing event {response_json:?} {room_name:?} {timestamp:?}");
        tx.send((event_json, room_name, timestamp)).unwrap();
    });

    tokio::spawn(async move {
        while let Some((event, room, timestamp)) = rx.recv().await {
            matrixdir.write_event(&event, room, timestamp).unwrap();
        }
    });

    // client.sync_with_callback(SyncSettings::new(), |response| async move {
    //     eprintln!("got sync response {response:?}");
    //
    //     // for (room_id, room) in response.rooms.join {
    //     //     for event in room.timeline.events {
    //     //         channel.send(event).await.unwrap();
    //     //     }
    //     // }
    //
    //     LoopCtrl::Continue
    // }).await?;

    eprintln!("starting sync");
    client.sync(SyncSettings::new()).await?;

    Ok(())
}

#[derive(Parser, Debug)]
struct Cli {
    /// The homeserver to connect to.
    #[clap(value_parser)]
    homeserver: Url,

    /// The user name that should be used for the login.
    #[clap(value_parser)]
    user_name: String,

    /// Enable verbose logging output.
    #[clap(short, long, action)]
    verbose: bool,

    /// The path to root the matrixdir at.
    #[clap(short, long, default_value = "mdsync-matrix")]
    path: PathBuf,

    /// The name that this device will show up as, set on first registration.
    #[clap(short, long, default_value = "mdsync-matrix")]
    initial_device_name: String,
}

async fn login(cli: &Cli) -> Result<Client> {
    let builder = Client::builder().homeserver_url(&cli.homeserver);

    let client = builder.build().await?;

    println!("password:");
    let mut password = String::new();
    std::io::stdin()
        .read_line(&mut password)
        .expect("error: unable to read password");
    let password = password.trim();
    println!("Got password {password:?}");

    client
        .matrix_auth()
        .login_username(&cli.user_name, &password)
        .initial_device_display_name(&cli.initial_device_name)
        .await?;

    Ok(client)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.verbose {
        tracing_subscriber::fmt::init();
    }

    let client = login(&cli).await?;

    std::fs::create_dir_all(&cli.path).unwrap();
    let matrixdir = matrixdir::MatrixDir::new_writer(cli.path).unwrap();

    sync(client, matrixdir).await?;

    Ok(())
}
