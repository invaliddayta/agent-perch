//! The JNI surface of `libperch_android.so`: three static natives of
//! `org.agentperch.app.Engine` plus the shim's `Engine.Host` callback.
//!
//! ```java
//! static native String init(String configJson, Host host);
//! static native String call(String op, String argJson);
//! static native String unlocked(String token, byte[] key); // key wiped on both sides
//! interface Host { String host(String op, String argJson); }
//! ```

use crate::engine::{Config, Engine, Host, system_clock};
use crate::http::Http;
use jni::JNIEnv;
use jni::JavaVM;
use jni::objects::{GlobalRef, JByteArray, JClass, JObject, JString, JValue};
use jni::sys::jstring;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();

/// The shim's Host object, callable from any thread (attached as a daemon on first use).
struct JniHost {
    vm: JavaVM,
    obj: GlobalRef,
}

impl Host for JniHost {
    fn call(&self, op: &str, arg: &Value) -> Value {
        let Ok(mut env) = self.vm.attach_current_thread_as_daemon() else {
            return Value::Null;
        };
        let r = env.with_local_frame(8, |env| -> jni::errors::Result<Value> {
            let jop = env.new_string(op)?;
            let jarg = env.new_string(arg.to_string())?;
            let out = env
                .call_method(
                    &self.obj,
                    "host",
                    "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                    &[JValue::Object(&jop), JValue::Object(&jarg)],
                )?
                .l()?;
            if out.is_null() {
                return Ok(Value::Null);
            }
            let s: String = env.get_string(&JString::from(out))?.into();
            Ok(serde_json::from_str(&s).unwrap_or(Value::Null))
        });
        match r {
            Ok(v) => v,
            Err(_) => {
                // A Java exception in the shim must not stay pending on this thread.
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_describe();
                    let _ = env.exception_clear();
                }
                Value::Null
            }
        }
    }
}

fn jstr(env: &mut JNIEnv, s: &JString) -> String {
    if s.is_null() {
        return String::new();
    }
    env.get_string(s).map(Into::into).unwrap_or_default()
}

fn ret(env: &mut JNIEnv, v: &Value) -> jstring {
    env.new_string(v.to_string())
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

fn guarded(env: &mut JNIEnv, f: impl FnOnce(&mut JNIEnv) -> Value) -> jstring {
    let v = catch_unwind(AssertUnwindSafe(|| f(env))).unwrap_or_else(|p| {
        let msg = p
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "panic".into());
        json!({"error": format!("engine panic: {msg}")})
    });
    ret(env, &v)
}

/// Builds the engine from the shim's config (once per process; later calls keep the first).
pub fn config_from(v: &Value) -> Config {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Config {
        files_dir: PathBuf::from(s("filesDir")),
        cache_dir: PathBuf::from(s("cacheDir")),
        default_server: s("defaultServer"),
        version_code: v.get("versionCode").and_then(Value::as_i64).unwrap_or(0),
        version_name: s("versionName"),
        device: s("device"),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_agentperch_app_Engine_init<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    config: JString<'l>,
    host: JObject<'l>,
) -> jstring {
    let cfg_json = jstr(&mut env, &config);
    let host_ref = env.new_global_ref(&host).ok();
    let vm = env.get_java_vm().ok();
    guarded(&mut env, move |_| {
        let v: Value = serde_json::from_str(&cfg_json).unwrap_or(Value::Null);
        let e = ENGINE.get_or_init(|| {
            let host: Arc<dyn Host> = match (vm, host_ref) {
                (Some(vm), Some(obj)) => Arc::new(JniHost { vm, obj }),
                _ => Arc::new(crate::engine::NoHost),
            };
            Engine::new(
                config_from(&v),
                v.get("legacy").filter(|l| l.is_object()),
                host,
                Http::default(),
                system_clock(),
            )
        });
        // The Keystore's current public keys (if any), so the phone code is always current.
        if let Some(k) = v.get("phoneKeys").filter(|k| k.is_object()) {
            e.remember_phone_keys(k);
        }
        json!({"ok": true, "server": e.server()})
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_agentperch_app_Engine_call<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    op: JString<'l>,
    arg: JString<'l>,
) -> jstring {
    let op = jstr(&mut env, &op);
    let arg = jstr(&mut env, &arg);
    guarded(&mut env, move |_| {
        let Some(e) = ENGINE.get() else {
            return json!({"error": "engine not initialised"});
        };
        let a: Value = serde_json::from_str(&arg).unwrap_or(json!({}));
        e.call(&op, &a)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_agentperch_app_Engine_unlocked<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    token: JString<'l>,
    key: JByteArray<'l>,
) -> jstring {
    let token = jstr(&mut env, &token);
    let mut k = if key.is_null() {
        Vec::new()
    } else {
        env.convert_byte_array(&key).unwrap_or_default()
    };
    guarded(&mut env, move |_| {
        let Some(e) = ENGINE.get() else {
            crate::util::wipe(&mut k);
            return json!({"error": "engine not initialised"});
        };
        e.approve_unlocked(&token, &mut k)
    })
}
