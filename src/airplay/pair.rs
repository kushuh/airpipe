//! The RTSP side of pairing: POSTs the messages built by
//! [`crate::crypto::pairing`] to `/pair-setup` and `/pair-verify`.

use anyhow::{Result, anyhow, bail};

use super::connection::{Connection, USER_AGENT};
use crate::crypto::pairing::{DeviceKeys, Setup, Verify};
use crate::discovery::Device;
use crate::proto::rtsp::Request;
use crate::store::LocalIdentity;

/// RTSP status for "pairing required" (Connection Authorization Required).
const STATUS_AUTH_REQUIRED: u16 = 470;
/// `X-Apple-HKP` value for pairing with long-term keys (PIN or password).
/// Transient pairing uses [`Setup::hkp_header`] ("4").
const HKP_NORMAL: &str = "3";

/// Transient pairing (no PIN). Returns the shared secret.
pub(super) async fn transient(conn: &mut Connection) -> Result<Vec<u8>> {
    let mut setup = Setup::transient();
    let post = |body: Vec<u8>, hkp: &str| {
        Request::new("POST", "/pair-setup").header("X-Apple-HKP", hkp).body("application/octet-stream", body)
    };
    let m2 = conn.request(post(setup.m1(), setup.hkp_header())).await?;
    if m2.status() == Some(STATUS_AUTH_REQUIRED) {
        bail!("speaker requires PIN pairing: run `airpipe pair`");
    }
    if m2.status() != Some(200) {
        bail!("pair-setup M1 rejected: {} {}", m2.status().unwrap_or(0), m2.reason());
    }
    let m3 = setup.m3(&m2.body)?;
    let m4 = conn.request_ok(post(m3, setup.hkp_header())).await?;
    setup.m4(&m4.body)?.ok_or_else(|| anyhow!("transient pairing did not yield a key"))
}

/// pair-verify with keys from an earlier `airpipe pair`. Returns the shared secret.
pub(super) async fn verify(conn: &mut Connection, identity: &LocalIdentity, keys: &DeviceKeys) -> Result<Vec<u8>> {
    let mut verify = Verify::new();
    let post = |body: Vec<u8>| {
        Request::new("POST", "/pair-verify").header("X-Apple-HKP", HKP_NORMAL).body("application/octet-stream", body)
    };
    let m2 = conn.request_ok(post(verify.m1())).await?;
    let m3 = verify.m3(&m2.body, &identity.pairing, keys)?;
    let m4 = conn.request_ok(post(m3)).await?;
    Ok(verify.m4(&m4.body)?)
}

/// Full PIN/password pairing (`airpipe pair`). Returns the device keys to store.
///
/// Every request carries `X-Apple-Client-Name`, as sessions do. Apple
/// receivers on OS 27 (Apple TV, HomeView) generate the PIN but do not show
/// it without that header (pyatv PR 2894, airpipe#31).
pub async fn with_pin(
    device: &Device,
    identity: &LocalIdentity,
    client_name: &str,
    ask_pin: impl FnOnce() -> Result<String>,
    password: Option<String>,
) -> Result<DeviceKeys> {
    let headers = vec![
        ("User-Agent".to_string(), USER_AGENT.to_string()),
        ("X-Apple-Client-Name".to_string(), client_name.to_string()),
    ];
    let mut conn = Connection::connect(device.address, headers).await?;

    let secret = match password {
        Some(p) => p,
        None => {
            // Ask the device to display a PIN, then ask the user for it.
            conn.request_ok(Request::new("POST", "/pair-pin-start").header("X-Apple-HKP", HKP_NORMAL)).await?;
            ask_pin()?
        }
    };
    let mut setup = Setup::with_password(secret.trim());
    let post = |body: Vec<u8>| {
        Request::new("POST", "/pair-setup").header("X-Apple-HKP", HKP_NORMAL).body("application/octet-stream", body)
    };
    let m2 = conn.request_ok(post(setup.m1())).await?;
    let m3 = setup.m3(&m2.body)?;
    let m4 = conn.request_ok(post(m3)).await?;
    setup.m4(&m4.body)?;
    let m5 = setup.m5(&identity.pairing)?;
    let m6 = conn.request_ok(post(m5)).await?;
    Ok(setup.m6(&m6.body)?)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::crypto::pairing::Identity;

    #[tokio::test]
    async fn pin_pairing_names_the_client() {
        // A receiver that reads `/pair-pin-start`, then refuses it.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let receiver = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut buf = [0; 1024];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "connection closed mid-request");
                request.extend_from_slice(&buf[..n]);
            }
            socket
                .write_all(b"RTSP/1.0 500 Internal Server Error\r\nCSeq: 1\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        });

        let device = Device {
            name: "HomeView".into(),
            address,
            device_id: String::new(),
            model: String::new(),
            manufacturer: String::new(),
            firmware: String::new(),
            features: 0,
            flags: 0,
        };
        let identity = LocalIdentity { pairing: Identity::generate(), device_id: String::new() };
        let result = with_pin(&device, &identity, "Living room PC", || Ok(String::new()), None).await;
        assert!(result.is_err(), "the receiver refused /pair-pin-start");

        let request = receiver.await.unwrap();
        assert!(request.starts_with("POST /pair-pin-start RTSP/1.0\r\n"), "{request}");
        assert!(request.contains("\r\nX-Apple-Client-Name: Living room PC\r\n"), "{request}");
    }
}
