// SPDX-License-Identifier: AGPL-3.0-only
//! `com.voltget.android.core.Native`: the functions the app calls, and its
//! listener.

use std::sync::{Arc, OnceLock, RwLock};

use jni::errors::{LogErrorAndDefault, ThrowRuntimeExAndDefault};
use jni::objects::{Global, JByteArray, JClass, JObject, JString, JValue};
use jni::{jni_sig, jni_str, Env, EnvUnowned, JavaVM};
use jni::sys::{jboolean, jlong};
use tokio::runtime::Runtime;
use voltget_app_api::logfile::LogSink;
use voltget_app_api::track_tool::TrackTool;

use crate::bridge::{Bridge, CallError, StartConfig};
use crate::tracks::{self, SystemMuxer};

static RT: OnceLock<Runtime> = OnceLock::new();
static BRIDGE: RwLock<Option<Arc<Bridge>>> = RwLock::new(None);
static LISTENER: OnceLock<Listener> = OnceLock::new();
static LOG: OnceLock<Arc<LogSink>> = OnceLock::new();

struct Listener {
    vm: JavaVM,
    object: Global<JObject<'static>>,
}

impl Listener {
    fn run(&self, f: impl FnOnce(&mut Env, &JObject) -> jni::errors::Result<()>) {
        // The runtime's threads stay attached: attaching for each event would
        // make a Java thread object every time.
        let r = self.vm.attach_current_thread(|env| -> jni::errors::Result<()> {
            env.with_local_frame(8, |env| -> jni::errors::Result<()> {
                let r = f(env, self.object.as_ref());
                if env.exception_check() {
                    env.exception_describe();
                    env.exception_clear();
                }
                r
            })
        });
        if let Err(e) = r {
            tracing::warn!(error = %e, "the app's listener could not be called");
        }
    }

    fn events(&self, json: &str) {
        self.run(|env, o| {
            let s = env.new_string(json)?;
            env.call_method(o, jni_str!("onEvents"), jni_sig!((JString) -> void), &[JValue::Object(&s)])?;
            Ok(())
        });
    }

    fn result(&self, call: jlong, ok: bool, json: &str) {
        self.run(|env, o| {
            let s = env.new_string(json)?;
            env.call_method(o, jni_str!("onResult"), jni_sig!((jlong, jboolean, JString) -> void), &[JValue::Long(call), JValue::Bool(ok), JValue::Object(&s)])?;
            Ok(())
        });
    }
}

/// Ask the app to copy or read tracks (`MediaTool.kt`), on this thread.
fn media(job: i64, request: &str) -> Option<String> {
    let mut answer = None;
    LISTENER.get()?.run(|env, o| {
        let s = env.new_string(request)?;
        let r = env.call_method(o, jni_str!("onMedia"), jni_sig!((jlong, JString) -> JString), &[JValue::Long(job), JValue::Object(&s)])?.l()?;
        if !r.is_null() {
            answer = Some(env.cast_local::<JString>(r)?.try_to_string(env)?);
        }
        Ok(())
    });
    answer
}

/// `mediaStopped(job)`: whether a copy under way is to stop.
#[no_mangle]
pub extern "system" fn Java_com_voltget_android_core_Native_mediaStopped<'l>(_: EnvUnowned<'l>, _: JClass<'l>, job: jlong) -> jboolean {
    tracks::stopped(job)
}

fn reply(call: jlong, r: Result<serde_json::Value, CallError>) {
    let Some(l) = LISTENER.get() else { return };
    match r {
        Ok(v) => l.result(call, true, &v.to_string()),
        Err(e) => l.result(call, false, &serde_json::to_string(&e).unwrap_or_default()),
    }
}

fn start_logging() {
    use tracing_subscriber::prelude::*;
    let sink = LogSink::new();
    if LOG.set(sink.clone()).is_err() {
        return;
    }
    let _ = tracing_subscriber::registry().with(tracing_subscriber::EnvFilter::new("info")).with(voltget_app_api::logfile::layer(sink)).try_init();
}

/// `init(context, listener)`: once per process, before anything else.
#[no_mangle]
pub extern "system" fn Java_com_voltget_android_core_Native_init<'l>(mut env: EnvUnowned<'l>, _: JClass<'l>, context: JObject<'l>, listener: JObject<'l>) {
    env.with_env(|env| -> jni::errors::Result<()> {
        start_logging();
        rustls_platform_verifier::android::init_with_env(env, context)?;
        let listener = Listener { vm: env.get_java_vm()?, object: env.new_global_ref(listener)? };
        let _ = LISTENER.set(listener);
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `start(config, key, call)`: start the Core; the answer comes to
/// `onResult(call, …)`. A Core already running answers at once.
#[no_mangle]
pub extern "system" fn Java_com_voltget_android_core_Native_start<'l>(mut env: EnvUnowned<'l>, _: JClass<'l>, config: JString<'l>, key: JByteArray<'l>, call: jlong) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let config = config.try_to_string(env)?;
        if !key.is_null() {
            let mut k = env.convert_byte_array(&key)?;
            if let Err(e) = voltget_app_api::set_secrets_key(&k) {
                tracing::warn!(error = %e, "saved logins and cookies cannot be kept");
            }
            k.iter_mut().for_each(|b| *b = 0);
        }
        let rt = RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(workers()).thread_stack_size(4 << 20).enable_all().thread_name("voltget-core").build().expect("a tokio runtime"));
        rt.spawn(async move {
            reply(call, start(&config).await);
        });
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// Two to four: the transfers wait far more than they compute, and phones
/// pair a few fast cores with many slow ones.
fn workers() -> usize {
    std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(2).clamp(2, 4)
}

async fn start(config: &str) -> Result<serde_json::Value, CallError> {
    static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = STARTING.lock().await;
    if BRIDGE.read().unwrap().is_none() {
        let config: StartConfig = serde_json::from_str(config).map_err(|e| CallError { code: "invalid_request", message: e.to_string() })?;
        if let (Some(sink), Some(dir)) = (LOG.get(), config.log_dir.clone()) {
            sink.set_dir(dir, 7);
        }
        let tool = (config.api_level > 0).then(|| Arc::new(SystemMuxer::new(config.api_level, Box::new(media))) as Arc<dyn TrackTool>);
        let bridge = Bridge::start(
            config,
            tool,
            Arc::new(|json: String| {
                if let Some(l) = LISTENER.get() {
                    l.events(&json);
                }
            }),
        )
        .await?;
        *BRIDGE.write().unwrap() = Some(Arc::new(bridge));
    }
    Ok(serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }))
}

/// `setNetworks(json)`: what `ConnectivityManager` says now.
#[no_mangle]
pub extern "system" fn Java_com_voltget_android_core_Native_setNetworks<'l>(mut env: EnvUnowned<'l>, _: JClass<'l>, json: JString<'l>) {
    env.with_env(|env| -> jni::errors::Result<()> {
        match serde_json::from_str(&json.try_to_string(env)?) {
            Ok(list) => voltget_core::android::set_networks(list),
            Err(e) => tracing::error!(error = %e, "the networks could not be read"),
        }
        Ok(())
    })
    .resolve::<LogErrorAndDefault>()
}

/// `call(method, args, call)`: the answer comes to `onResult(call, …)`.
#[no_mangle]
pub extern "system" fn Java_com_voltget_android_core_Native_call<'l>(mut env: EnvUnowned<'l>, _: JClass<'l>, method: JString<'l>, args: JString<'l>, call: jlong) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let (method, args) = (method.try_to_string(env)?, args.try_to_string(env)?);
        let bridge = BRIDGE.read().unwrap().clone();
        match (RT.get(), bridge) {
            (Some(rt), Some(b)) => {
                rt.spawn(async move { reply(call, b.call(&method, &args).await) });
            }
            _ => reply(call, Err(CallError { code: "not_started", message: "VoltGet has not started".into() })),
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `shutdown(call)`: everything stops cleanly and the state is saved. The
/// Core can be started again after.
#[no_mangle]
pub extern "system" fn Java_com_voltget_android_core_Native_shutdown<'l>(mut env: EnvUnowned<'l>, _: JClass<'l>, call: jlong) {
    env.with_env(|_| -> jni::errors::Result<()> {
        let bridge = BRIDGE.write().unwrap().take();
        match (RT.get(), bridge) {
            (Some(rt), Some(b)) => {
                rt.spawn(async move { reply(call, b.shutdown().await.map(|()| serde_json::Value::Null)) });
            }
            _ => reply(call, Ok(serde_json::Value::Null)),
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

// `jboolean` names the listener's signature above.
const _: Option<jboolean> = None;
