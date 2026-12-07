//! Home Assistant (crate::mqtt) on the real server: what it is shown (the server, each vehicle,
//! the car's data), what its commands do, its settings (GET / PUT /api/mqtt, admins only) and the
//! changes that make it read again at once (the live-update hub).

use super::Server;
use crate::core::http::{Ctx, HttpError, Reply};
use crate::mqtt::ha::{slug, Alert, Control, Device, Entity, Snapshot, NONE};
use crate::mqtt::{Mqtt, Settings, Source};
use serde_json::{json, Value};
use std::sync::{Arc, Weak};

const KEY: &str = "mqtt";
const PUBLISHED_KEY: &str = "mqtt-published";

pub struct Wired {
    srv: Weak<Server>,
}

pub fn make(srv: &Arc<Server>) -> Arc<Mqtt> {
    Mqtt::new(Arc::new(Wired { srv: Arc::downgrade(srv) }), srv.rt.clone())
}

pub fn stored(srv: &Server) -> Result<Settings, String> {
    let v = srv.state.db.get(KEY).map_err(|e| e.to_string())?;
    Ok(Settings::from_stored(&v.unwrap_or(Value::Null)))
}

/// At the start: connect when it is set up, and read again whenever the app announces a change.
pub fn start(srv: &Arc<Server>, m: &Arc<Mqtt>) {
    match stored(srv) {
        Ok(s) => m.apply(s),
        Err(e) => srv.state.log.warn(format!("Home Assistant (MQTT) is not started: its settings could not be read: {e}")),
    }
    let (hub, m) = (srv.state.hub.clone(), m.clone());
    srv.rt.spawn(async move {
        let Some(mut sub) = hub.subscribe() else { return };
        while let Some(frame) = sub.rx.recv().await {
            if frame.starts_with(b"event: changed") {
                m.poke();
            }
        }
    });
}

/// GET /api/mqtt
pub fn get(srv: &Server, m: &Mqtt) -> Result<Reply, HttpError> {
    let s = stored(srv).map_err(|e| HttpError::new(500, &format!("The Home Assistant settings could not be read: {e}")))?;
    Ok(Reply::json(json!({ "settings": s.public(), "status": m.status() })))
}

/// PUT /api/mqtt
pub fn put(srv: &Server, m: &Mqtt, c: &mut Ctx) -> Result<Reply, HttpError> {
    let _held = crate::setting_edit();
    let old = stored(srv).map_err(|e| HttpError::new(500, &format!("The Home Assistant settings could not be read: {e}")))?;
    let body = c.body.clone().unwrap_or(Value::Null);
    let new = old.changed(&body).map_err(|e| HttpError::new(400, &e))?;
    srv.state.db.set(KEY, &new.to_stored()).map_err(|e| HttpError::new(500, &format!("The Home Assistant settings could not be saved: {e}")))?;
    let what = if !new.enabled { "off".to_string() } else { format!("on, broker {}:{}{}", new.host, new.port, if new.tls { " (TLS)" } else { "" }) };
    let controls: Vec<&str> = [(new.conversions, "conversions"), (new.vehicles, "vehicles"), (new.maintenance, "maintenance")].iter().filter(|x| x.0).map(|x| x.1).collect();
    srv.state.audit.info(format!("Home Assistant (MQTT) settings saved: {what}; controls: {}: {}", if controls.is_empty() { "none".into() } else { controls.join(", ") }, c.by(c.user.as_deref())));
    m.apply(new.clone());
    Ok(Reply::json(json!({ "settings": new.public(), "status": m.status() })))
}

/// A size in GB (memory in MB): Home Assistant's MQTT sensors take no suggested
/// unit, so bytes would be shown as bytes. The owner can still pick another
/// unit in Home Assistant, as it is a data_size.
fn size(id: &str, name: &str, v: Option<f64>) -> Entity {
    let (unit, per) = if id == "memory" { ("MB", 1e6) } else { ("GB", 1e9) };
    let e = Entity::new(id, "sensor", name).with("device_class", json!("data_size")).with("unit_of_measurement", json!(unit)).with("state_class", json!("measurement")).with("suggested_display_precision", json!(if id == "memory" { 0 } else { 2 }));
    match v.filter(|x| x.is_finite()) {
        Some(b) => e.state(format!("{:.3}", b / per)),
        None => e.number(None),
    }
}

fn count(id: &str, name: &str, v: Option<f64>, icon: &str) -> Entity {
    Entity::new(id, "sensor", name).number(v).with("state_class", json!("measurement")).with("icon", json!(icon))
}

fn button(id: &str, name: &str, icon: &str, c: Control) -> Entity {
    Entity::new(id, "button", name).with("icon", json!(icon)).with("payload_press", json!("PRESS")).control(c)
}

fn iso(ms: f64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64).map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_else(|| NONE.into())
}

/// Home Assistant's device class for a CAN value's unit (only pairs it accepts).
fn class_of(id: &str, unit: &str) -> Option<&'static str> {
    Some(match unit {
        "km/h" | "mph" => "speed",
        "%" if id == "battery" => "battery",
        "km" | "mi" | "m" | "ft" => "distance",
        "°C" | "°F" => "temperature",
        "W" | "kW" => "power",
        "V" => "voltage",
        "A" => "current",
        "kWh" | "Wh" => "energy_storage",
        "bar" | "psi" | "kPa" => "pressure",
        "h" | "min" | "s" => "duration",
        _ => return None,
    })
}

/// The running (or last) conversion: its snapshot, or None.
fn current_job(srv: &Server) -> Option<Value> {
    let conv = srv.converter()?;
    let r = conv.bridge.invoke("getCurrent", None, None);
    r["value"].as_object().map(|_| r["value"].clone())
}

const ACTIVE: [&str; 10] = ["discovering", "waiting", "staging", "encoding", "writing-telemetry", "verifying", "copying", "replacing", "paused", "paused_network"];

/// (done, total, failed) clips of a job
fn tally(job: &Value) -> (f64, f64, f64) {
    let c = &job["itemStateCounts"];
    if c.is_object() && job["itemCount"].is_number() {
        let n = |k: &str| c[k].as_f64().unwrap_or(0.0);
        return (n("completed") + n("skipped") + n("failed"), job["itemCount"].as_f64().unwrap_or(0.0), n("failed"));
    }
    let items: Vec<&Value> = job["items"].as_array().map(|a| a.iter().filter(|i| i["kind"] == "video").collect()).unwrap_or_default();
    let is = |s: &str| items.iter().filter(|i| i["state"] == s).count() as f64;
    (is("completed") + is("skipped") + is("failed"), items.len() as f64, is("failed"))
}

impl Wired {
    fn srv(&self) -> Result<Arc<Server>, String> {
        self.srv.upgrade().ok_or_else(|| "the server is stopping".to_string())
    }

    fn server_device(&self, srv: &Server, s: &Settings, version: &str) -> Device {
        let mut e = Vec::new();
        let ops = srv.ops();
        // overview
        let open = ops.map(|o| crate::ops::store::list(&o.ctx.read_db(), true, 200, None)).and_then(Result::ok).unwrap_or_default();
        let level = |l: &str| open.iter().filter(|n| n["level"] == l).count();
        e.push(count("alerts_open", "Open alerts", Some(open.len() as f64), "mdi:bell-alert").attrs(json!({ "critical": level("critical"), "warning": level("warning"), "info": level("info"), "titles": open.iter().take(20).map(|n| n["title"].clone()).collect::<Vec<_>>() })));
        let last = ops.and_then(|o| o.health.last());
        let bad: Vec<Value> = last.as_ref().and_then(|l| l["checks"].as_array()).map(|c| c.iter().filter(|x| x["status"] == "bad").map(|x| x["label"].clone()).collect()).unwrap_or_default();
        e.push(count("health_failing", "Health checks failing", last.as_ref().map(|_| bad.len() as f64), "mdi:stethoscope").attrs(json!({ "failing": bad, "checked": last.as_ref().and_then(|l| l["at"].as_f64()).map(iso) })));
        e.push(Entity::new("health_problem", "binary_sensor", "Health problem").with("device_class", json!("problem")).on(!bad.is_empty() || level("critical") > 0));
        let infos: Vec<_> = srv.app().vehicles.list().iter().filter_map(|v| super::ops::vehicle_info(srv, &v.id)).collect();
        let sum = |f: &dyn Fn(&crate::ops::ctx::VehicleInfo) -> Option<f64>| -> Option<f64> { infos.iter().map(f).sum::<Option<f64>>() };
        e.push(size("footage_total", "Footage", sum(&|v| v.footage_bytes)));
        e.push(size("recycle_bin_total", "Recycle Bin", sum(&|v| v.bin_bytes)));
        e.push(size("memory", "Memory used", crate::ops::diag::rss_bytes()).with("entity_category", json!("diagnostic")));
        e.push(Entity::new("shares_down", "sensor", "Shares down").number(Some(infos.iter().filter(|v| !v.status.as_ref().is_some_and(|s| s.healthy)).count() as f64)).with("icon", json!("mdi:folder-network")));
        // conversions
        let job = current_job(srv);
        let active = job.as_ref().is_some_and(|j| j["state"].as_str().is_some_and(|s| ACTIVE.contains(&s)));
        let state = if active { job.as_ref().and_then(|j| j["state"].as_str()).unwrap_or("idle").replace('_', " ") } else { "idle".into() };
        let (done, total, failed) = job.as_ref().filter(|_| active).map(tally).unwrap_or((0.0, 0.0, 0.0));
        e.push(Entity::new("conversion", "sensor", "Conversion").state(state).with("icon", json!("mdi:movie-cog")).attrs(json!({ "done": done as u64, "total": total as u64, "failed": failed as u64, "folder": job.as_ref().filter(|_| active).and_then(|j| j["config"]["sourceRoot"].as_str()) })));
        e.push(Entity::new("conversion_progress", "sensor", "Conversion progress").number(if active && total > 0.0 { Some((done / total * 1000.0).round() / 10.0) } else { None }).with("unit_of_measurement", json!("%")).with("icon", json!("mdi:progress-clock")));
        e.push(Entity::new("converting", "binary_sensor", "Converting").with("device_class", json!("running")).on(active && !job.as_ref().is_some_and(|j| j["state"].as_str().is_some_and(|s| s.starts_with("paused")))));
        let paused = active && job.as_ref().is_some_and(|j| j["state"].as_str().is_some_and(|s| s.starts_with("paused")));
        e.push(Entity::new("conversion_paused", "switch", "Conversion paused").on(paused).with("icon", json!("mdi:pause-circle")).control(Control::Conversions));
        let auto = srv.converter().map(|c| c.bridge.invoke("getAuto", None, None)["value"].clone()).unwrap_or(Value::Null);
        e.push(Entity::new("auto_convert", "switch", "Automatic conversion").on(auto["settings"]["enabled"] == true).with("icon", json!("mdi:autorenew")).control(Control::Conversions));
        let conc = job.as_ref().filter(|_| active).and_then(|j| j["config"]["concurrency"].as_f64()).or_else(|| auto["settings"]["config"]["concurrency"].as_f64());
        e.push(Entity::new("clips_at_once", "number", "Clips at once").number(conc).with("min", json!(1)).with("max", json!(64)).with("step", json!(1)).with("mode", json!("box")).with("icon", json!("mdi:layers-triple")).control(Control::Conversions));
        e.push(button("check_auto_now", "Check for new footage to convert", "mdi:magnify-scan", Control::Conversions));
        // updates
        if let Some(o) = ops {
            if let Ok(u) = o.updates.status() {
                let mine = u["current"]["build"].as_u64().map(|b| format!("Build {b}")).unwrap_or_else(|| version.to_string());
                let latest = if u["updateAvailable"] == true { u["latest"]["build"].as_u64().map(|b| format!("Build {b}")).unwrap_or_else(|| "newer".into()) } else { mine.clone() };
                let notes: Vec<String> = u["latest"]["notes"].as_array().map(|a| a.iter().flat_map(|b| b["changes"].as_array().cloned().unwrap_or_default()).map(|c| format!("{}: {}", c["type"].as_str().unwrap_or(""), c["text"].as_str().unwrap_or(""))).collect()).unwrap_or_default();
                let summary: String = notes.join("\n").chars().take(250).collect();
                let mut st = json!({ "installed_version": mine, "latest_version": latest, "title": "Sentry Manager", "release_url": "https://github.com/skittles-fivem/Sentry-Manager/releases" });
                if !summary.is_empty() {
                    st["release_summary"] = json!(summary);
                }
                e.push(Entity::new("update", "update", "Update").state(st.to_string()).with("entity_category", json!("diagnostic")));
                e.push(Entity::new("critical_update", "binary_sensor", "Critical update").with("device_class", json!("update")).on(u["critical"].is_object()).attrs(json!({ "reason": u["critical"]["reason"] })));
            }
        }
        e.push(Entity::new("alert", "event", "Alert").with("event_types", json!(["critical", "warning", "info"])).with("icon", json!("mdi:bell-ring")));
        // maintenance
        e.push(button("run_health_check", "Run health check", "mdi:stethoscope", Control::Maintenance));
        e.push(button("check_updates", "Check for updates", "mdi:update", Control::Maintenance));
        e.push(button("clear_jobs", "Clear finished jobs", "mdi:broom", Control::Maintenance));
        let _ = s;
        Device { id: "server".into(), name: "Sentry Manager".into(), model: "Server", entities: e }
    }

    fn vehicle_device(&self, srv: &Server, s: &Settings, v: &crate::footage::vehicles::Vehicle) -> Device {
        let app = srv.app();
        let info = super::ops::vehicle_info(srv, &v.id);
        let summary = crate::footage::routes::vehicle_summary(app, v).unwrap_or(Value::Null);
        let inv = &summary["inventory"];
        let mut e = Vec::new();
        let share = info.as_ref().and_then(|i| i.status.clone());
        e.push(Entity::new("share", "binary_sensor", "Footage share").with("device_class", json!("connectivity")).on(share.as_ref().is_some_and(|s| s.healthy)).attrs(json!({ "writable": share.as_ref().and_then(|s| s.writable), "error": share.as_ref().and_then(|s| s.last_error.clone()) })));
        e.push(Entity::new("scanning", "binary_sensor", "Scanning").with("device_class", json!("running")).on(summary["scanning"] == true));
        e.push(size("footage", "Footage", info.as_ref().and_then(|i| i.footage_bytes)));
        e.push(count("recordings", "Recordings", info.as_ref().and_then(|i| i.recordings), "mdi:filmstrip-box-multiple"));
        e.push(count("days_kept", "Days kept", inv["days"].as_f64(), "mdi:calendar-range").with("unit_of_measurement", json!("d")));
        e.push(Entity::new("oldest_day", "sensor", "Oldest footage").state(inv["firstDay"].as_str().unwrap_or(NONE)).with("device_class", json!("date")));
        e.push(Entity::new("newest_day", "sensor", "Newest footage").state(inv["lastDay"].as_str().unwrap_or(NONE)).with("device_class", json!("date")));
        e.push(Entity::new("last_scan", "sensor", "Last scan").state(inv["scannedAt"].as_f64().map(iso).unwrap_or_else(|| NONE.into())).with("device_class", json!("timestamp")).with("entity_category", json!("diagnostic")));
        e.push(size("recycle_bin", "Recycle Bin", info.as_ref().and_then(|i| i.bin_bytes)));
        e.push(size("share_free", "Share free space", share.as_ref().and_then(|s| s.free_bytes)));
        e.push(Entity::new("days_until_full", "sensor", "Days until full").number(info.as_ref().and_then(|i| i.days_left).map(|d| d.floor())).with("unit_of_measurement", json!("d")).with("icon", json!("mdi:harddisk-plus")));
        // Sentry USB
        if let Some(can) = srv.can() {
            let u = can.usb.api(&v.id);
            if u["present"] == true {
                e.push(Entity::new("sentry_usb", "sensor", "Sentry USB").state(u["state"].as_str().unwrap_or(NONE)).with("icon", json!("mdi:usb-flash-drive")).attrs(json!({ "summary": u["summary"], "detail": u["detail"], "last_archive": u["archive"]["result"], "files_in_transfer": u["transfer"]["files"], "expected_finish": u["transfer"]["expectedFinishAt"].as_f64().map(iso) })));
            }
            // car data from the CAN Bridge
            if s.car_data {
                if let Some((latest, place)) = can.car_now(&v.id) {
                    for st in &latest.stats {
                        let id = format!("car_{}", slug(st.id));
                        let mut x = Entity::new(&id, "sensor", st.label);
                        x = match &st.value {
                            Value::Number(n) => x.number(n.as_f64()).with("state_class", json!("measurement")),
                            other => x.state(other.as_str().unwrap_or(NONE).to_string()),
                        };
                        if !st.unit.is_empty() && st.value.is_number() {
                            x = x.with("unit_of_measurement", json!(st.unit));
                            if let Some(c) = class_of(st.id, &st.unit) {
                                x = x.with("device_class", json!(c));
                            }
                        }
                        e.push(x);
                    }
                    e.push(Entity::new("car_updated", "sensor", "Car data updated").state(iso(latest.at)).with("device_class", json!("timestamp")).with("entity_category", json!("diagnostic")));
                    e.push(Entity::new("car_stale", "binary_sensor", "Car data stale").on(latest.stale).with("entity_category", json!("diagnostic")));
                    if let Some((la, lo, acc)) = place {
                        let mut a = json!({ "latitude": la, "longitude": lo });
                        if let Some(acc) = acc {
                            a["gps_accuracy"] = json!(acc);
                        }
                        e.push(Entity::new("location", "device_tracker", "Location").with("source_type", json!("gps")).attrs(a));
                    }
                }
            }
        }
        e.push(button("scan_now", "Scan now", "mdi:refresh", Control::Vehicles));
        e.push(button("reconnect_share", "Reconnect share", "mdi:lan-connect", Control::Vehicles));
        Device { id: format!("vehicle_{}", slug(&v.id)), name: v.name.clone(), model: "Vehicle", entities: e }
    }

    fn vehicle_of(&self, srv: &Server, device: &str) -> Option<crate::footage::vehicles::Vehicle> {
        let want = device.strip_prefix("vehicle_")?;
        srv.app().vehicles.list().into_iter().find(|v| slug(&v.id) == want)
    }
}

impl Source for Wired {
    fn snapshot(&self, s: &Settings) -> Snapshot {
        let Ok(srv) = self.srv() else { return Snapshot::default() };
        let info = crate::ops::build::read_build_info(&srv.state.config.app_root);
        let version = info["build"].as_u64().map(|b| format!("Build {b}")).or_else(|| info["sha"].as_str().map(|s| s.chars().take(7).collect())).unwrap_or_else(|| "built from source".into());
        let mut devices = vec![self.server_device(&srv, s, &version)];
        for v in srv.app().vehicles.list() {
            devices.push(self.vehicle_device(&srv, s, &v));
        }
        let alerts = srv
            .ops()
            .and_then(|o| crate::ops::store::list(&o.ctx.read_db(), true, 200, None).ok())
            .unwrap_or_default()
            .iter()
            .filter_map(|n| {
                Some(Alert {
                    id: n["id"].as_i64()?,
                    level: n["level"].as_str().unwrap_or("info").to_string(),
                    kind: n["kind"].as_str().unwrap_or("").to_string(),
                    title: n["title"].as_str().unwrap_or("").to_string(),
                    message: n["message"].as_str().unwrap_or("").to_string(),
                    vehicle: n["vehicleId"].as_str().map(String::from),
                })
            })
            .collect();
        Snapshot { version, devices, alerts }
    }

    fn command(&self, device: &str, entity: &str, payload: &str) -> Result<String, String> {
        let srv = self.srv()?;
        let audit = |what: &str| srv.state.audit.info(format!("{what}: by Home Assistant (MQTT)"));
        let on = match payload.trim() {
            "ON" => Some(true),
            "OFF" => Some(false),
            _ => None,
        };
        let conv = || srv.converter().ok_or_else(|| "the converter is still starting".to_string());
        let checked = |r: Value| -> Result<Value, String> {
            if r["ok"] == true {
                Ok(r["value"].clone())
            } else {
                Err(format!("the converter said {}", r["error"]["code"].as_str().unwrap_or("no")))
            }
        };
        if device == "server" {
            return match entity {
                "conversion_paused" => {
                    let on = on.ok_or("send ON or OFF")?;
                    let job = current_job(&srv).filter(|j| j["state"].as_str().is_some_and(|s| ACTIVE.contains(&s))).ok_or("no conversion is running")?;
                    let id = job["id"].clone();
                    checked(conv()?.bridge.invoke(if on { "pause" } else { "resume" }, Some(json!({ "jobId": id })), None))?;
                    audit(if on { "Conversion paused" } else { "Conversion resumed" });
                    Ok(format!("conversion {}", if on { "paused" } else { "resumed" }))
                }
                "auto_convert" => {
                    let on = on.ok_or("send ON or OFF")?;
                    let c = conv()?;
                    let st = checked(c.bridge.invoke("getAuto", None, None))?;
                    let s = &st["settings"];
                    let mut next = json!({
                        "enabled": on,
                        "intervalMinutes": s["intervalMinutes"].as_u64().unwrap_or(60),
                        "keepRunning": s["keepRunning"].as_bool().unwrap_or(true),
                        "openAtLogin": s["openAtLogin"].as_bool().unwrap_or(false),
                        "holdManual": s["holdManual"].as_bool().unwrap_or(false),
                        "window": s["window"].clone(),
                        "config": s["config"].clone()
                    });
                    if !on {
                        next["config"] = Value::Null;
                    }
                    checked(c.bridge.invoke("setAuto", Some(next), None)).map_err(|e| if e.contains("AUTO_CONFIG_REQUIRED") { "set up automatic conversion once in the Encoder page first".to_string() } else { e })?;
                    audit(if on { "Automatic conversion turned on" } else { "Automatic conversion turned off" });
                    Ok(format!("automatic conversion {}", if on { "on" } else { "off" }))
                }
                "clips_at_once" => {
                    let n: f64 = payload.trim().parse().map_err(|_| "send a number")?;
                    let n = n.round();
                    if !(1.0..=64.0).contains(&n) {
                        return Err("clips at once is from 1 to 64".into());
                    }
                    let job = current_job(&srv).filter(|j| j["state"].as_str().is_some_and(|s| ACTIVE.contains(&s))).ok_or("it can be changed while a conversion runs")?;
                    if job["config"]["lanes"].as_array().is_some_and(|l| !l.is_empty()) {
                        return Err("this conversion uses lanes per device: change them in the Encoder page".into());
                    }
                    checked(conv()?.bridge.invoke("setConcurrency", Some(json!({ "jobId": job["id"], "concurrency": n as u64 })), None))?;
                    audit(&format!("Clips at once set to {n}"));
                    Ok(format!("clips at once set to {n}"))
                }
                "check_auto_now" => {
                    checked(conv()?.bridge.invoke("checkAutoNow", None, None))?;
                    Ok("checked for new footage to convert".into())
                }
                "run_health_check" => {
                    let o = srv.ops().ok_or("the server is starting")?.clone();
                    std::thread::spawn(move || {
                        o.health.run(&*o.ctx, Some(&o.snapshots), false);
                    });
                    Ok("health check started".into())
                }
                "check_updates" => {
                    let o = srv.ops().ok_or("the server is starting")?;
                    o.updates.check().map_err(|e| e.to_string())?;
                    Ok("checked for updates".into())
                }
                "clear_jobs" => {
                    let st = &srv.state;
                    if let Some(f) = st.hooks.settle_conversions.get() {
                        f();
                    }
                    let keep = st.hooks.conversions_active.get().map(|f| f()).unwrap_or_default();
                    let n = st.jobs.clear(None, &keep).map_err(|e| e.to_string())?;
                    audit(&format!("Jobs cleared: {n} finished job(s)"));
                    Ok(format!("{n} finished job(s) cleared"))
                }
                _ => Err("no such control".into()),
            };
        }
        let v = self.vehicle_of(&srv, device).ok_or("no such vehicle")?;
        let app = srv.app().clone();
        match entity {
            "scan_now" => {
                let job = app.core.job_start("scan", Some(&v.id), &format!("Refresh inventory of {}", v.name))?;
                let (a, id) = (app.clone(), v.id.clone());
                std::thread::spawn(move || match a.scan_now(&id, false) {
                    Ok(e) => a.core.job_finish(job, "done", &format!("{} recordings, {} files", e.recordings.len(), e.files), None),
                    Err(err) => a.core.job_finish(job, "failed", &err.message, None),
                });
                Ok(format!("scan of {} started", v.name))
            }
            "reconnect_share" => {
                app.vehicles.share(&v.id).ok_or("this vehicle has no share")?.reconnect();
                audit(&format!("Share of {} reconnected", v.name));
                Ok(format!("share of {} reconnecting", v.name))
            }
            _ => Err("no such control".into()),
        }
    }

    fn log(&self, level: &str, message: &str) {
        let Ok(srv) = self.srv() else { return };
        match level {
            "warn" => srv.state.log.warn(message.to_string()),
            "error" => srv.state.log.error(message.to_string()),
            _ => srv.state.log.info(message.to_string()),
        }
    }

    fn published(&self) -> Vec<String> {
        let Ok(srv) = self.srv() else { return vec![] };
        srv.state.db.get(PUBLISHED_KEY).ok().flatten().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
    }

    fn set_published(&self, topics: &[String]) {
        if let Ok(srv) = self.srv() {
            if let Err(e) = srv.state.db.set(PUBLISHED_KEY, &json!(topics)) {
                srv.state.log.warn(format!("Home Assistant (MQTT): the list of its entities was not kept: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn car_units_get_classes_home_assistant_accepts() {
        assert_eq!(class_of("speed", "km/h"), Some("speed"));
        assert_eq!(class_of("battery", "%"), Some("battery"));
        assert_eq!(class_of("other", "%"), None);
        assert_eq!(class_of("tire1", "bar"), Some("pressure"));
        assert_eq!(class_of("gear", ""), None);
    }

    #[test]
    fn job_tallies_from_counts_or_items() {
        let counted = json!({ "itemCount": 10, "itemStateCounts": { "completed": 4, "skipped": 1, "failed": 2, "queued": 3 } });
        assert_eq!(tally(&counted), (7.0, 10.0, 2.0));
        let listed = json!({ "items": [{ "kind": "video", "state": "completed" }, { "kind": "video", "state": "queued" }, { "kind": "telemetry", "state": "completed" }] });
        assert_eq!(tally(&listed), (1.0, 2.0, 0.0));
    }
}
