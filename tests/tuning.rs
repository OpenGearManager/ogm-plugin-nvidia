// SPDX-License-Identifier: MIT
//! Tuning probation and fan control against the simulated GPU.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ogm_plugin_api::schema::DeviceClass;
use ogm_plugin_api::{
    Connection, Device, DeviceContext, DeviceId, DeviceInfo, Event, EventSink, Value, Values,
};
use ogm_plugin_nvidia::sim::SimGpu;
use ogm_plugin_nvidia::{
    CONFIRM_SECONDS, CORE_OFFSET, FAN_CURVE, FAN_MODE, GpuDevice, POWER_LIMIT, REVERT_IN,
};
use serde_json::json;

fn info() -> DeviceInfo {
    DeviceInfo {
        id: DeviceId::new("nvidia", "sim", "GPU-1"),
        plugin: "nvidia".into(),
        model: "sim".into(),
        name: "Sim GPU".into(),
        vendor: "NVIDIA".into(),
        class: DeviceClass::Gpu,
        serial: Some("GPU-1".into()),
        connection: Connection::Pci {
            address: "0000:01:00.0".into(),
        },
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ogm-nvidia-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

type Events = Arc<Mutex<Vec<Event>>>;

async fn open(gpu: &Arc<SimGpu>, dir: &std::path::Path) -> (GpuDevice, Events) {
    let events: Events = Arc::default();
    let sink = {
        let events = events.clone();
        EventSink::new(move |e| events.lock().unwrap().push(e))
    };
    let ctx = DeviceContext {
        device: info().id,
        events: sink,
        data_dir: Some(dir.to_path_buf()),
    };
    (GpuDevice::open(info(), gpu.clone(), ctx).await, events)
}

fn vals(pairs: &[(&str, Value)]) -> Values {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn settings_events(events: &Events) -> Vec<Values> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::SettingsChanged {
                values,
                by_device: true,
                ..
            } => Some(values.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_tuning_reverts() {
    let gpu = Arc::new(SimGpu::new());
    let dir = temp_dir("revert");
    let (dev, events) = open(&gpu, &dir).await;

    let r = dev
        .apply(&vals(&[
            (CORE_OFFSET, json!(150)),
            (POWER_LIMIT, json!(380)),
        ]))
        .await
        .unwrap();
    assert_eq!(r.applied.len(), 2, "{r:?}");
    let confirm = r.confirm.expect("needs confirmation");
    assert_eq!(confirm.confirm_action, "confirm_tuning");
    assert_eq!(gpu.st().core_offset, 150);
    assert_eq!(gpu.st().power_limit, 380);
    // The pending marker is on disk before the timer runs out.
    let saved = std::fs::read_to_string(dir.join("tuning.json")).unwrap();
    assert!(saved.contains("\"pending\": true"), "{saved}");

    tokio::time::sleep(Duration::from_secs(u64::from(CONFIRM_SECONDS) + 2)).await;
    // Let the blocking revert finish.
    for _ in 0..50 {
        if gpu.st().core_offset == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(gpu.st().core_offset, 0);
    assert_eq!(gpu.st().power_limit, 350);
    let restored = settings_events(&events);
    assert_eq!(
        restored.last().unwrap(),
        &vals(&[(CORE_OFFSET, json!(0)), (POWER_LIMIT, json!(350))])
    );
    let got = dev.get(&[CORE_OFFSET.into()]).await.unwrap();
    assert_eq!(got[CORE_OFFSET], json!(0));
    // Countdown was reported, ending at 0.
    let revert_in: Vec<Value> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::StateChanged { values, .. } => values.get(REVERT_IN).cloned(),
            _ => None,
        })
        .collect();
    assert_eq!(revert_in.first(), Some(&json!(CONFIRM_SECONDS)));
    assert_eq!(revert_in.last(), Some(&json!(0)));
}

#[tokio::test(start_paused = true)]
async fn confirmed_tuning_sticks_and_reapplies_without_probation() {
    let gpu = Arc::new(SimGpu::new());
    let dir = temp_dir("confirm");
    {
        let (dev, _) = open(&gpu, &dir).await;
        dev.apply(&vals(&[(CORE_OFFSET, json!(100))]))
            .await
            .unwrap();
        dev.invoke("confirm_tuning", Value::Null).await.unwrap();
        tokio::time::sleep(Duration::from_secs(u64::from(CONFIRM_SECONDS) + 2)).await;
        assert_eq!(gpu.st().core_offset, 100);
        dev.close().await.unwrap();
        assert_eq!(gpu.st().core_offset, 100, "closing keeps confirmed tuning");
    }
    // Reboot: hardware back at defaults, the core re-applies the stored value.
    gpu.st().core_offset = 0;
    let (dev, _) = open(&gpu, &dir).await;
    let r = dev
        .apply(&vals(&[(CORE_OFFSET, json!(100))]))
        .await
        .unwrap();
    assert!(r.confirm.is_none(), "confirmed values need no confirmation");
    assert_eq!(gpu.st().core_offset, 100);
}

#[tokio::test(start_paused = true)]
async fn crash_during_probation_restores_confirmed() {
    let gpu = Arc::new(SimGpu::new());
    let dir = temp_dir("crash");
    {
        let (dev, _) = open(&gpu, &dir).await;
        dev.apply(&vals(&[(CORE_OFFSET, json!(300))]))
            .await
            .unwrap();
        assert_eq!(gpu.st().core_offset, 300);
        // Simulate a hard crash: the device is never closed or dropped.
        std::mem::forget(dev);
    }
    // After the "reboot" the hardware may still hold the value (driver not reloaded).
    let (dev, events) = open(&gpu, &dir).await;
    assert_eq!(gpu.st().core_offset, 0, "restored on open");
    // The core re-applies the unconfirmed value from the config file: refused once.
    let r = dev
        .apply(&vals(&[(CORE_OFFSET, json!(300))]))
        .await
        .unwrap();
    assert!(r.applied.is_empty());
    assert_eq!(r.failed.len(), 1);
    assert!(r.failed[0].reason.contains("never confirmed"));
    assert_eq!(gpu.st().core_offset, 0);
    assert_eq!(
        settings_events(&events).last().unwrap(),
        &vals(&[(CORE_OFFSET, json!(0))])
    );
    // The user may try again afterwards (with a new probation).
    let r = dev
        .apply(&vals(&[(CORE_OFFSET, json!(300))]))
        .await
        .unwrap();
    assert!(r.confirm.is_some());
    assert_eq!(gpu.st().core_offset, 300);
}

#[tokio::test(start_paused = true)]
async fn revert_and_reset_actions() {
    let gpu = Arc::new(SimGpu::new());
    let dir = temp_dir("actions");
    let (dev, _) = open(&gpu, &dir).await;
    dev.apply(&vals(&[(POWER_LIMIT, json!(300))]))
        .await
        .unwrap();
    dev.invoke("revert_tuning", Value::Null).await.unwrap();
    assert_eq!(gpu.st().power_limit, 350);

    dev.apply(&vals(&[(POWER_LIMIT, json!(300))]))
        .await
        .unwrap();
    dev.invoke("confirm_tuning", Value::Null).await.unwrap();
    dev.invoke("reset_tuning", Value::Null).await.unwrap();
    assert_eq!(gpu.st().power_limit, 350);
    assert_eq!(gpu.st().clock_limit, None);
    let saved = std::fs::read_to_string(dir.join("tuning.json")).unwrap();
    assert!(saved.contains("350"), "{saved}");
}

#[tokio::test(start_paused = true)]
async fn permission_errors_are_reported() {
    let gpu = Arc::new(SimGpu::new());
    gpu.st().deny = true;
    let dir = temp_dir("deny");
    let (dev, _) = open(&gpu, &dir).await;
    let r = dev
        .apply(&vals(&[
            (CORE_OFFSET, json!(50)),
            (FAN_MODE, json!("fixed")),
        ]))
        .await
        .unwrap();
    assert!(r.applied.is_empty());
    assert_eq!(r.failed.len(), 2);
    assert!(r.confirm.is_none(), "nothing changed, nothing to confirm");
    assert!(r.failed[0].reason.contains("permission denied"));
}

#[tokio::test(start_paused = true)]
async fn fan_curve_follows_temperature_and_closes_to_auto() {
    let gpu = Arc::new(SimGpu::new());
    let dir = temp_dir("fan");
    let (dev, _) = open(&gpu, &dir).await;
    gpu.st().temperature = 70;
    dev.apply(&vals(&[
        (FAN_MODE, json!("curve")),
        (FAN_CURVE, json!([[40, 30], [80, 70]])),
    ]))
    .await
    .unwrap();
    assert_eq!(gpu.st().fans, Some(60));
    gpu.st().temperature = 95;
    tokio::time::sleep(Duration::from_secs(3)).await;
    for _ in 0..50 {
        if gpu.st().fans == Some(100) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(gpu.st().fans, Some(100), "emergency speed");
    dev.close().await.unwrap();
    assert_eq!(gpu.st().fans, None, "driver controls the fans again");
}
