//! `GET` and `POST /session/privacy-curtain`: read and live-toggle the host's physical
//! monitor privacy curtain (`off` / `blank` / `poster`).
use super::{Failure, Reply, caller, json, read_body, require, require_view_or_launch};
use axum::{
    Extension,
    extract::{Request, State},
    http::StatusCode,
};
use butterpollo_config::config::PrivacyCurtainMode as HostMode;
use butterpollo_session::native::LAUNCH;
use butterpollo_stream::{privacy_curtain::CurtainSnapshot, state::Shared, tls::Connection};
use rubylight_native_api::{
    error::ErrorCode,
    privacy_curtain::{
        PrivacyCurtainMode as WireMode, PrivacyCurtainStatus, PrivacyCurtainToggleRequest,
    },
};

fn to_wire_mode(mode: HostMode) -> WireMode {
    match mode {
        HostMode::Off => WireMode::Off,
        HostMode::Blank => WireMode::Blank,
        HostMode::Poster => WireMode::Poster,
    }
}

fn to_wire_status(snap: CurtainSnapshot) -> PrivacyCurtainStatus {
    PrivacyCurtainStatus {
        mode: to_wire_mode(snap.mode),
        active: snap.active,
        emergency_dismissed: snap.emergency_dismissed,
        can_toggle: snap.can_toggle,
        monitors_covered: snap.monitors_covered,
    }
}

/// Whether `uuid` (with `host_control`) may toggle the curtain right now: Host control,
/// or the device playing the game. Both sides are normalized to the paired device, so a
/// second-screen stream's owner matches either screen of that device.
fn may_toggle(h: &Shared, uuid: &str, host_control: bool) -> bool {
    host_control
        || h.session_snapshot().owner.as_deref().is_some_and(|owner| {
            butterpollo_session::state::device_uuid(owner)
                == butterpollo_session::state::device_uuid(uuid)
        })
}

/// `GET /session/privacy-curtain`.
pub async fn read(State(h): State<Shared>, Extension(c): Extension<Connection>) -> Reply {
    let client = caller(&h, &c)?;
    require_view_or_launch(&client)?;
    let can_toggle = may_toggle(
        &h,
        &client.uuid,
        butterpollo_session::native::host_control(&client),
    );
    let snap = h.privacy_curtain.snapshot(can_toggle);
    Ok(json(StatusCode::OK, &to_wire_status(snap)))
}

/// `POST /session/privacy-curtain` with `{"mode": "off" | "blank" | "poster"}`.
pub async fn toggle(
    State(h): State<Shared>,
    Extension(c): Extension<Connection>,
    request: Request,
) -> Reply {
    let client = caller(&h, &c)?;
    require(&client, LAUNCH, "Launch applications")?;
    let bytes = read_body(request).await?;
    let req: PrivacyCurtainToggleRequest = serde_json::from_slice(&bytes).map_err(|error| {
        Failure::new(
            ErrorCode::InvalidRequest,
            format!("The body is not a privacy curtain request: {error}."),
        )
    })?;
    let mode = match req.mode {
        WireMode::Off => HostMode::Off,
        WireMode::Blank => HostMode::Blank,
        WireMode::Poster => HostMode::Poster,
        WireMode::Unknown => {
            return Err(Failure::new(
                ErrorCode::InvalidRequest,
                "mode must be off, blank, or poster.",
            )
            .into());
        }
    };
    // Only the device playing the game, or a device with Host control, may move the
    // physical monitors' curtain; rechecked here, right before it runs, so a body that
    // trickled in while ownership changed cannot act on the arrival snapshot.
    let caller_uuid = client.uuid.clone();
    let host_control = butterpollo_session::native::host_control(&client);
    let h_clone = h.clone();
    let toggled = tokio::task::spawn_blocking(move || {
        may_toggle(&h_clone, &caller_uuid, host_control)
            .then(|| h_clone.privacy_curtain.set_mode(mode, &h_clone.directory))
    })
    .await
    .map_err(|_| {
        Failure::new(
            ErrorCode::Internal,
            "Privacy curtain toggle task terminated unexpectedly.",
        )
    })?;
    let snap = toggled.ok_or_else(|| {
        Failure::new(
            ErrorCode::NotSessionOwner,
            "Only the device playing the game, or a device with Host control, can toggle the privacy curtain.",
        )
    })?;
    Ok(json(StatusCode::OK, &to_wire_status(snap)))
}
