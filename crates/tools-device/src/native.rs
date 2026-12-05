//! Android 原生能力的 JNI 实现（运行在 JNI 服务线程上）。
//!
//! 所有函数接收 `(env, activity)`；activity 即 NativeActivity（是 Context）。

use anyhow::{anyhow, Result};
use jni::objects::{JObject, JString, JValue};
use jni::sys::jint;
use jni::JNIEnv;
use serde_json::json;

use crate::jni_glue::jerr;

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

fn to_java_string<'local>(env: &mut JNIEnv<'local>, s: &str) -> Result<JObject<'local>> {
    Ok(env.new_string(s).map_err(|e| jerr(env, e))?.into())
}

fn java_to_string(env: &mut JNIEnv, obj: JObject) -> Result<String> {
    if obj.is_null() {
        return Ok(String::new());
    }
    let js = JString::from(obj);
    let s = env.get_string(&js).map_err(|e| jerr(env, e))?;
    Ok(s.to_string_lossy().into_owned())
}

fn get_service<'local>(env: &mut JNIEnv<'local>, act: &JObject, name: &str) -> Result<JObject<'local>> {
    let s = to_java_string(env, name)?;
    let v = env
        .call_method(
            act,
            "getSystemService",
            "(Ljava/lang/String;)Ljava/lang/Object;",
            &[JValue::Object(&s)],
        )
        .map_err(|e| jerr(env, e))?;
    Ok(v.l().map_err(|e| jerr(env, e))?)
}

fn get_static_uri<'local>(env: &mut JNIEnv<'local>, class_path: &str) -> Result<JObject<'local>> {
    let cls = env.find_class(class_path).map_err(|e| jerr(env, e))?;
    let v = env
        .get_static_field(cls, "CONTENT_URI", "Landroid/net/Uri;")
        .map_err(|e| jerr(env, e))?;
    Ok(v.l().map_err(|e| jerr(env, e))?)
}

fn string_array<'local>(env: &mut JNIEnv<'local>, items: &[&str]) -> Result<JObject<'local>> {
    let cls = env.find_class("java/lang/String").map_err(|e| jerr(env, e))?;
    let arr = env
        .new_object_array(items.len() as i32, cls, JObject::null())
        .map_err(|e| jerr(env, e))?;
    for (i, s) in items.iter().enumerate() {
        let jo = to_java_string(env, s)?;
        env.set_object_array_element(&arr, i as jint, jo)
            .map_err(|e| jerr(env, e))?;
    }
    Ok(arr.into())
}

/// 执行 ContentResolver 查询，逐行取出字符串列
fn query_rows(
    env: &mut JNIEnv,
    act: &JObject,
    uri_class: &str,
    projection: &[&str],
    selection: Option<&str>,
    selection_args: Option<Vec<String>>,
    order: &str,
    str_cols: &[usize],
    int_cols: &[(usize, &str)],
) -> Result<Vec<serde_json::Value>> {
    let resolver = env
        .call_method(act, "getContentResolver", "()Landroid/content/ContentResolver;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let uri = get_static_uri(env, uri_class)?;
    let proj = string_array(env, projection)?;

    let sel = match selection {
        Some(s) => to_java_string(env, s)?,
        None => JObject::null(),
    };
    let args = match selection_args {
        Some(items) => {
            let refs: Vec<&str> = items.iter().map(|s| s.as_str()).collect();
            string_array(env, &refs)?
        }
        None => JObject::null(),
    };

    let order_s = to_java_string(env, order)?;
    let cursor = env
        .call_method(
            &resolver,
            "query",
            "(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;",
            &[
                JValue::Object(&uri),
                JValue::Object(&proj),
                JValue::Object(&sel),
                JValue::Object(&args),
                JValue::Object(&order_s),
            ],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;

    let mut rows = Vec::new();
    if cursor.is_null() {
        return Ok(rows);
    }
    loop {
        let more = env
            .call_method(&cursor, "moveToNext", "()Z", &[])
            .map_err(|e| jerr(env, e))?
            .z()
            .map_err(|e| jerr(env, e))?;
        if !more {
            break;
        }
        let mut row = serde_json::Map::new();
        for &col in str_cols {
            let v = env
                .call_method(&cursor, "getString", "(I)Ljava/lang/String;", &[JValue::Int(col as jint)])
                .map_err(|e| jerr(env, e))?
                .l()
                .map_err(|e| jerr(env, e))?;
            row.insert(projection[col].to_string(), json!(java_to_string(env, v)?));
        }
        for &(col, kind) in int_cols {
            let v = env
                .call_method(&cursor, "getInt", "(I)I", &[JValue::Int(col as jint)])
                .map_err(|e| jerr(env, e))?
                .i()
                .map_err(|e| jerr(env, e))?;
            row.insert(format!("{kind}"), json!(v));
        }
        rows.push(row.into());
    }
    let _ = env.call_method(&cursor, "close", "()V", &[]);
    Ok(rows)
}

// ---------------------------------------------------------------------------
// 基础能力
// ---------------------------------------------------------------------------

pub fn clipboard_set(env: &mut JNIEnv, act: &JObject, text: &str) -> Result<()> {
    let cm = get_service(env, act, "clipboard")?;
    if cm.is_null() {
        return Err(anyhow!("剪贴板服务不可用"));
    }
    let label = to_java_string(env, "mobileharness")?;
    let content = to_java_string(env, text)?;
    let clip = env
        .call_static_method(
            "android/content/ClipData",
            "newPlainText",
            "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;",
            &[JValue::Object(&label), JValue::Object(&content)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    env.call_method(&cm, "setPrimaryClip", "(Landroid/content/ClipData;)V", &[JValue::Object(&clip)])
        .map_err(|e| jerr(env, e))?;
    Ok(())
}

pub fn clipboard_get(env: &mut JNIEnv, act: &JObject) -> Result<String> {
    let cm = get_service(env, act, "clipboard")?;
    if cm.is_null() {
        return Err(anyhow!("剪贴板服务不可用"));
    }
    let clip = env
        .call_method(&cm, "getPrimaryClip", "()Landroid/content/ClipData;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    if clip.is_null() {
        return Ok(String::new());
    }
    let item = env
        .call_method(&clip, "getItemAt", "(I)Landroid/content/ClipData$Item;", &[JValue::Int(0)])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let cs = env
        .call_method(&item, "getText", "()Ljava/lang/CharSequence;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    if cs.is_null() {
        return Ok(String::new());
    }
    java_to_string(env, cs)
}

/// 需要在带 Looper 的线程上调用（JNI 服务线程已 prepare）
pub fn toast(env: &mut JNIEnv, act: &JObject, msg: &str) -> Result<()> {
    let text = to_java_string(env, msg)?;
    let toast = env
        .call_static_method(
            "android/widget/Toast",
            "makeText",
            "(Landroid/content/Context;Ljava/lang/CharSequence;I)Landroid/widget/Toast;",
            &[JValue::Object(act), JValue::Object(&text), JValue::Int(0)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    env.call_method(&toast, "show", "()V", &[]).map_err(|e| jerr(env, e))?;
    Ok(())
}

pub fn vibrate(env: &mut JNIEnv, act: &JObject, ms: u64) -> Result<()> {
    let vib = get_service(env, act, "vibrator")?;
    if vib.is_null() {
        return Err(anyhow!("设备不支持震动"));
    }
    let effect = env
        .call_static_method(
            "android/os/VibrationEffect",
            "createOneShot",
            "(JI)Landroid/os/VibrationEffect;",
            &[JValue::Long(ms as i64), JValue::Int(255)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    env.call_method(&vib, "vibrate", "(Landroid/os/VibrationEffect;)V", &[JValue::Object(&effect)])
        .map_err(|e| jerr(env, e))?;
    Ok(())
}

pub fn device_info(env: &mut JNIEnv, _act: &JObject) -> Result<serde_json::Value> {
    let build = env.find_class("android/os/Build").map_err(|e| jerr(env, e))?;
    let version = env.find_class("android/os/Build$VERSION").map_err(|e| jerr(env, e))?;

    let mut field_str = |cls: &jni::objects::JClass, name: &str| -> Result<String> {
        let v = env
            .get_static_field(cls, name, "Ljava/lang/String;")
            .map_err(|e| jerr(env, e))?;
        let obj = v.l().map_err(|e| jerr(env, e))?;
        java_to_string(env, obj)
    };

    let model = field_str(&build, "MODEL")?;
    let manufacturer = field_str(&build, "MANUFACTURER")?;
    let device = field_str(&build, "DEVICE")?;
    let fingerprint = field_str(&build, "FINGERPRINT")?;
    let release = field_str(&version, "RELEASE")?;

    let sdk = env
        .get_static_field(&version, "SDK_INT", "I")
        .map_err(|e| jerr(env, e))?
        .i()
        .map_err(|e| jerr(env, e))?;

    let abis_v = env
        .get_static_field(&build, "SUPPORTED_ABIS", "[Ljava/lang/String;")
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let abis_arr = jni::objects::JObjectArray::from(abis_v);
    let n = env.get_array_length(&abis_arr).map_err(|e| jerr(env, e))? as usize;
    let mut abis = Vec::new();
    for i in 0..n.min(4) {
        let e = env
            .get_object_array_element(&abis_arr, i as jint)
            .map_err(|e| jerr(env, e))?;
        abis.push(java_to_string(env, e)?);
    }

    Ok(json!({
        "manufacturer": manufacturer,
        "model": model,
        "device": device,
        "android_release": release,
        "sdk_int": sdk,
        "abis": abis,
        "fingerprint": fingerprint,
    }))
}

pub fn network_status(env: &mut JNIEnv, act: &JObject) -> Result<serde_json::Value> {
    let cm = get_service(env, act, "connectivity")?;
    if cm.is_null() {
        return Err(anyhow!("网络服务不可用"));
    }
    let net = env
        .call_method(&cm, "getActiveNetwork", "()Landroid/net/Network;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    if net.is_null() {
        return Ok(json!({ "online": false, "type": "none" }));
    }
    let caps = env
        .call_method(
            &cm,
            "getNetworkCapabilities",
            "(Landroid/net/Network;)Landroid/net/NetworkCapabilities;",
            &[JValue::Object(&net)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    if caps.is_null() {
        return Ok(json!({ "online": false, "type": "none" }));
    }
    let mut has_transport = |t: jint| -> Result<bool> {
        Ok(env
            .call_method(&caps, "hasTransport", "(I)Z", &[JValue::Int(t)])
            .map_err(|e| jerr(env, e))?
            .z()
            .map_err(|e| jerr(env, e))?)
    };
    let wifi = has_transport(1)?;
    let cellular = has_transport(2)?;
    let validated = env
        .call_method(&caps, "hasCapability", "(I)Z", &[JValue::Int(16)])
        .map_err(|e| jerr(env, e))?
        .z()
        .map_err(|e| jerr(env, e))?;
    let down_kbps = env
        .call_method(&caps, "getDownstreamBandwidthKbps", "()I", &[])
        .map_err(|e| jerr(env, e))?
        .i()
        .map_err(|e| jerr(env, e))?;
    let up_kbps = env
        .call_method(&caps, "getUpstreamBandwidthKbps", "()I", &[])
        .map_err(|e| jerr(env, e))?
        .i()
        .map_err(|e| jerr(env, e))?;

    let net_type = if wifi {
        "wifi"
    } else if cellular {
        "cellular"
    } else {
        "other"
    };
    Ok(json!({
        "online": validated,
        "type": net_type,
        "validated": validated,
        "downlink_mbps": down_kbps / 1000,
        "uplink_mbps": up_kbps / 1000,
    }))
}

pub fn battery(env: &mut JNIEnv, act: &JObject) -> Result<serde_json::Value> {
    let bm = get_service(env, act, "batterymanager")?;
    if bm.is_null() {
        return Err(anyhow!("电池服务不可用"));
    }
    // BATTERY_PROPERTY_CAPACITY = 4
    let level = env
        .call_method(&bm, "getIntProperty", "(I)I", &[JValue::Int(4)])
        .map_err(|e| jerr(env, e))?
        .i()
        .map_err(|e| jerr(env, e))?;
    Ok(json!({ "level_percent": level }))
}

pub fn installed_apps(env: &mut JNIEnv, act: &JObject, filter: &str, limit: usize) -> Result<Vec<String>> {
    let pm = env
        .call_method(act, "getPackageManager", "()Landroid/content/pm/PackageManager;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    // GET_META_DATA = 32
    let list = env
        .call_method(&pm, "getInstalledPackages", "(I)Ljava/util/List;", &[JValue::Int(32)])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let n = env
        .call_method(&list, "size", "()I", &[])
        .map_err(|e| jerr(env, e))?
        .i()
        .map_err(|e| jerr(env, e))?;

    let mut out = Vec::new();
    let filter = filter.to_lowercase();
    for i in 0..n {
        let pi = env
            .call_method(&list, "get", "(I)Ljava/lang/Object;", &[JValue::Int(i)])
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(|e| jerr(env, e))?;
        let name = env
            .get_field(&pi, "packageName", "Ljava/lang/String;")
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(|e| jerr(env, e))?;
        let name = java_to_string(env, name)?;
        let hit = filter.is_empty() || name.to_lowercase().contains(&filter);
        if hit {
            let ver = env
                .get_field(&pi, "versionName", "Ljava/lang/String;")
                .map_err(|e| jerr(env, e))?
                .l()
                .map_err(|e| jerr(env, e))?;
            let ver = java_to_string(env, ver)?;
            out.push(if ver.is_empty() { name } else { format!("{name} ({ver})") });
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
}

pub fn open_url(env: &mut JNIEnv, act: &JObject, url: &str) -> Result<()> {
    let action = to_java_string(env, "android.intent.action.VIEW")?;
    let intent = env
        .new_object("android/content/Intent", "(Ljava/lang/String;)V", &[JValue::Object(&action)])
        .map_err(|e| jerr(env, e))?;
    let u = to_java_string(env, url)?;
    let uri = env
        .call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[
            JValue::Object(&u),
        ])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let _ = env
        .call_method(&intent, "setData", "(Landroid/net/Uri;)Landroid/content/Intent;", &[
            JValue::Object(&uri),
        ])
        .map_err(|e| jerr(env, e))?;
    env.call_method(act, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])
        .map_err(|e| jerr(env, e))?;
    Ok(())
}

pub fn share_text(env: &mut JNIEnv, act: &JObject, text: &str, title: &str) -> Result<()> {
    let action = to_java_string(env, "android.intent.action.SEND")?;
    let send = env
        .new_object("android/content/Intent", "(Ljava/lang/String;)V", &[JValue::Object(&action)])
        .map_err(|e| jerr(env, e))?;
    let mime = to_java_string(env, "text/plain")?;
    let _ = env
        .call_method(&send, "setType", "(Ljava/lang/String;)Landroid/content/Intent;", &[
            JValue::Object(&mime),
        ])
        .map_err(|e| jerr(env, e))?;
    let key = to_java_string(env, "android.intent.extra.TEXT")?;
    let val = to_java_string(env, text)?;
    let _ = env
        .call_method(&send, "putExtra", "(Ljava/lang/String;Ljava/lang/String;)Landroid/content/Intent;", &[
            JValue::Object(&key),
            JValue::Object(&val),
        ])
        .map_err(|e| jerr(env, e))?;
    let title_s = to_java_string(env, if title.is_empty() { "分享" } else { title })?;
    let chooser = env
        .call_static_method(
            "android/content/Intent",
            "createChooser",
            "(Landroid/content/Intent;Ljava/lang/CharSequence;)Landroid/content/Intent;",
            &[JValue::Object(&send), JValue::Object(&title_s)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    env.call_method(act, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&chooser)])
        .map_err(|e| jerr(env, e))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 敏感能力（需运行时权限）
// ---------------------------------------------------------------------------

pub fn contacts_query(env: &mut JNIEnv, act: &JObject, name_filter: &str, limit: usize) -> Result<Vec<serde_json::Value>> {
    let (sel, args) = if name_filter.is_empty() {
        (None, None)
    } else {
        (
            Some("display_name LIKE ?"),
            Some(vec![format!("%{name_filter}%")]),
        )
    };
    query_rows(
        env,
        act,
        "android/provider/ContactsContract$CommonDataKinds$Phone",
        &["display_name", "number"],
        sel,
        args,
        &format!("display_name ASC LIMIT {limit}"),
        &[0, 1],
        &[],
    )
}

pub fn sms_query(env: &mut JNIEnv, act: &JObject, limit: usize) -> Result<Vec<serde_json::Value>> {
    query_rows(
        env,
        act,
        "android/provider/Telephony$Sms",
        &["address", "body", "date"],
        None,
        None,
        &format!("date DESC LIMIT {limit}"),
        &[0, 1],
        &[],
    )
}

pub fn calllog_query(env: &mut JNIEnv, act: &JObject, limit: usize) -> Result<Vec<serde_json::Value>> {
    let mut rows = query_rows(
        env,
        act,
        "android/provider/CallLog$Calls",
        &["number", "cached_name", "type", "date", "duration"],
        None,
        None,
        &format!("date DESC LIMIT {limit}"),
        &[0, 1, 3, 4],     // number / cached_name / date / duration（getString 自动转字符串）
        &[(2usize, "type")], // type 为 int 列
    )?;
    // type: 1=incoming 2=outgoing 3=missed
    for r in rows.iter_mut() {
        if let Some(obj) = r.as_object_mut() {
            if let Some(t) = obj.get("type").and_then(|v| v.as_i64()) {
                let label = match t {
                    1 => "incoming",
                    2 => "outgoing",
                    3 => "missed",
                    _ => "other",
                };
                obj.insert("type_label".into(), json!(label));
            }
        }
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// 运行时权限
// ---------------------------------------------------------------------------

pub fn permissions_status(env: &mut JNIEnv, act: &JObject, perms: &[String]) -> Result<serde_json::Value> {
    let mut out = serde_json::Map::new();
    for p in perms {
        let s = to_java_string(env, p)?;
        let r = env
            .call_method(act, "checkSelfPermission", "(Ljava/lang/String;)I", &[JValue::Object(&s)])
            .map_err(|e| jerr(env, e))?
            .i()
            .map_err(|e| jerr(env, e))?;
        out.insert(p.clone(), json!(if r == 0 { "granted" } else { "denied" }));
    }
    Ok(out.into())
}

/// 沉浸式全屏（隐藏状态栏/导航条），避免系统栏遮挡 egui 布局
pub fn set_immersive(env: &mut JNIEnv, act: &JObject) -> Result<()> {
    let window = env
        .call_method(act, "getWindow", "()Landroid/view/Window;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let decor = env
        .call_method(&window, "getDecorView", "()Landroid/view/View;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    // LAYOUT_STABLE | LAYOUT_HIDE_NAVIGATION | LAYOUT_FULLSCREEN | HIDE_NAVIGATION
    // | FULLSCREEN | IMMERSIVE | IMMERSIVE_STICKY
    env.call_method(&decor, "setSystemUiVisibility", "(I)V", &[JValue::Int(7942)])
        .map_err(|e| jerr(env, e))?;
    Ok(())
}

pub fn permissions_request(env: &mut JNIEnv, act: &JObject, perms: &[String]) -> Result<()> {
    let refs: Vec<&str> = perms.iter().map(|s| s.as_str()).collect();
    let arr = string_array(env, &refs)?;
    env.call_method(act, "requestPermissions", "([Ljava/lang/String;I)V", &[
        JValue::Object(&arr),
        JValue::Int(4242),
    ])
    .map_err(|e| jerr(env, e))?;
    Ok(())
}
