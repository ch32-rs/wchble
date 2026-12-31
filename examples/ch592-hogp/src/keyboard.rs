//! One volatile LE Secure Connections session with the isolated keyboard.
#[path = "../../ch58x-common/keyboard_map.rs"]
mod keyboard_map;
use keyboard_map::{HID_INFORMATION, REPORT_MAP};
#[path = "reports.rs"]
mod reports;
use super::central::{count, fail, stat};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use embassy_futures::join::join;
use embassy_time::{with_timeout, Duration};
use trouble_host::connection::ConnectionEvent;
use trouble_host::prelude::*;
use wchble::hci::SoftController;
use wchble::ll::ctrl::{feature_bits, FEATURE_LE_ENCRYPTION};
pub const FEATURES: [u8; 8] = feature_bits(&[FEATURE_LE_ENCRYPTION]);

#[no_mangle]
static CLIENT_STATS: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
pub fn inc(i: usize) {
    CLIENT_STATS[i].fetch_add(1, Relaxed);
}
pub fn put(i: usize, v: u32) {
    CLIENT_STATS[i].store(v, Relaxed);
}
type Client<'a> = GattClient<'a, SoftController, DefaultPacketPool, 1>;
type Host = Stack<'static, SoftController, DefaultPacketPool>;

pub async fn run(
    stack: &'static Host,
    conn: &Connection<'static, DefaultPacketPool>,
) -> bt_hci::param::Status {
    conn.set_bondable(false).unwrap_or_else(|_| fail(40));
    let client = Client::new(stack, conn).await.unwrap_or_else(|_| fail(41));
    let operations = async {
        let result = with_timeout(Duration::from_secs(20), async {
            conn.request_security().map_err(|_| 42u32)?;
            let mut paired = false;
            let mut encrypted = false;
            while !paired || !encrypted {
                match conn.next().await {
                    ConnectionEvent::PairingComplete {
                        security_level,
                        bond,
                    } if security_level.encrypted() && bond.is_none() => {
                        inc(16);
                        paired = true;
                    }
                    ConnectionEvent::Encrypted { security_level, .. }
                        if security_level.encrypted() =>
                    {
                        inc(17);
                        encrypted = true;
                    }
                    ConnectionEvent::Disconnected { .. } => return Err(43),
                    ConnectionEvent::PairingFailed(_) | ConnectionEvent::BondLost => {
                        return Err(44)
                    }
                    _ => {}
                }
            }
            if !conn.security_level().is_ok_and(|s| s.encrypted()) {
                return Err(45);
            }
            check(&client).await?;
            if !conn.security_level().is_ok_and(|s| s.encrypted()) {
                return Err(47);
            }
            Ok(())
        })
        .await
        .unwrap_or(Err(46));
        if let Err(stage) = result {
            put(31, stage);
        }
        conn.disconnect();
        result
    };
    let (ended, result) = join(client.task(), operations).await;
    if let Err(stage) = result {
        fail(stage)
    }
    if !matches!(
        ended,
        Err(trouble_host::BleHostError::BleHost(
            trouble_host::Error::Disconnected
        ))
    ) {
        fail(13)
    }
    let ConnectionEvent::Disconnected { reason } = conn.next().await else {
        fail(14)
    };
    reason
}

async fn check(client: &Client<'_>) -> Result<(), u32> {
    let services = client
        .services_by_uuid(&Uuid::new_short(0x1812))
        .await
        .map_err(|_| 50u32)?;
    let service = services.first().ok_or(51u32)?;
    let chars = client
        .characteristics::<10>(service)
        .await
        .map_err(|_| 52u32)?;
    count(stat::DISCOVERED);
    let find = |uuid| {
        chars
            .iter()
            .find(|c| c.uuid == Uuid::new_short(uuid))
            .ok_or(53u32)
    };
    let mut data = [0; 64];
    let n = client
        .read_characteristic(find(0x2a4a)?, &mut data)
        .await
        .map_err(|_| 54u32)?;
    if data[..n] != HID_INFORMATION {
        return Err(55);
    }
    count(stat::READS);
    let n = client
        .read_characteristic(find(0x2a4b)?, &mut data)
        .await
        .map_err(|_| 56u32)?;
    put(18, n as u32);
    put(
        19,
        data[..n].iter().fold(0x811c9dc5u32, |h, b| {
            (h ^ u32::from(*b)).wrapping_mul(0x01000193)
        }),
    );
    if data[..n] != REPORT_MAP {
        return Err(57);
    }
    count(stat::READS);
    let n = client
        .read_characteristic(find(0x2a4e)?, &mut data)
        .await
        .map_err(|_| 58u32)?;
    if n != 1 || data[0] != 1 {
        return Err(59);
    }
    count(stat::READS);
    let mut input = None;
    let mut output = None;
    for c in chars.iter().filter(|c| c.uuid == Uuid::new_short(0x2a4d)) {
        let reference = client
            .descriptor_by_uuid::<_, [u8]>(c, &Uuid::new_short(0x2908))
            .await
            .map_err(|_| 60u32)?;
        let n = client
            .read_descriptor(&reference, &mut data)
            .await
            .map_err(|_| 61u32)?;
        match &data[..n] {
            [0, 1] if input.is_none() => input = Some(c),
            [0, 2] if output.is_none() => output = Some(c),
            _ => return Err(62),
        }
    }
    let input = input.ok_or(63u32)?;
    let output = output.ok_or(64u32)?;
    put(20, u32::from(input.handle));
    put(21, u32::from(output.handle));
    client
        .write_characteristic(output, &[2])
        .await
        .map_err(|_| 65u32)?;
    count(stat::WRITES);
    let n = client
        .read_characteristic(output, &mut data)
        .await
        .map_err(|_| 66u32)?;
    if n != 1 || data[0] != 2 {
        return Err(67);
    }
    count(stat::READS);
    let mut listener = client.listen_all().map_err(|_| 68u32)?;
    let cccd = input.cccd_handle.ok_or(69u32)?;
    client
        .write_handle(cccd, &[1, 0])
        .await
        .map_err(|_| 70u32)?;
    inc(22);
    for code in [4, 0, 5, 0] {
        let notification = listener.next().await;
        if !reports::matches_input(
            input.handle,
            notification.handle(),
            code,
            notification.as_ref(),
        ) {
            return Err(71);
        }
        inc(23);
        inc(if code == 0 { 25 } else { 24 });
    }
    Ok(())
}
