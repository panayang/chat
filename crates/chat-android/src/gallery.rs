//! MediaStore gallery for pure NativeActivity. Android's system picker returns
//! through Activity.onActivityResult, which NativeActivity does not forward.
//! This uses runtime media permission and Android's MediaStore from Rust/JNI.
use android_activity::AndroidApp;
use jni::{
    JValue, jni_sig, jni_str,
    objects::{JObject, JString},
};
use std::{fmt, thread, time::Duration};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    id: i64,
    name: String,
}
impl fmt::Display for Item {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} · {}", self.name, self.id)
    }
}
fn sdk(app: AndroidApp) -> Result<i32, ()> {
    crate::clipboard::with_android_app(app, |env, _| {
        env.get_static_field(
            jni_str!("android/os/Build$VERSION"),
            jni_str!("SDK_INT"),
            jni_sig!("I"),
        )?
        .i()
    })
}
fn permission_names(sdk: i32) -> Vec<&'static str> {
    if sdk >= 34 {
        vec![
            "android.permission.READ_MEDIA_IMAGES",
            "android.permission.READ_MEDIA_VISUAL_USER_SELECTED",
        ]
    } else if sdk >= 33 {
        vec!["android.permission.READ_MEDIA_IMAGES"]
    } else {
        vec!["android.permission.READ_EXTERNAL_STORAGE"]
    }
}
fn allowed(app: AndroidApp, permissions: &[&str]) -> Result<bool, ()> {
    crate::clipboard::with_android_app(app, |env, activity| {
        for p in permissions {
            let p = env.new_string(*p)?;
            if env
                .call_method(
                    activity,
                    jni_str!("checkSelfPermission"),
                    jni_sig!("(Ljava/lang/String;)I"),
                    &[JValue::Object(&p)],
                )?
                .i()?
                == 0
            {
                return Ok(true);
            }
        }
        Ok(false)
    })
}
fn request(app: AndroidApp, permissions: &[&str]) -> Result<(), ()> {
    let owned: Vec<String> = permissions.iter().map(|s| (*s).to_owned()).collect();
    let app_ui = app.clone();
    app.run_on_java_main_thread(Box::new(move || {
        let _ = crate::clipboard::with_android_app(app_ui, |env, activity| {
            let null = JObject::null();
            let array = env.new_object_array(
                owned.len() as i32,
                jni_str!("java/lang/String"),
                &null,
            )?;
            for (i, p) in owned.iter().enumerate() {
                let value = env.new_string(p)?;
                array.set_element(env, i, &value)?;
            }
            env.call_method(
                activity,
                jni_str!("requestPermissions"),
                jni_sig!("([Ljava/lang/String;I)V"),
                &[JValue::Object(&array), JValue::Int(391)],
            )?;
            Ok(())
        });
    }));
    Ok(())
}
/// Permission is requested only after the user opens the gallery. The NDK has
/// no permission-result callback, so poll while the system dialog is open.
pub fn list(app: AndroidApp) -> Result<Vec<Item>, String> {
    let sdk = sdk(app.clone())
        .map_err(|_| "无法访问 Android 媒体库 / Android media library unavailable")?;
    let names = permission_names(sdk);
    if !allowed(app.clone(), &names).unwrap_or(false) {
        request(app.clone(), &names)
            .map_err(|_| "无法请求图片访问权限 / Could not request media permission")?;
        for _ in 0..120 {
            thread::sleep(Duration::from_millis(250));
            if allowed(app.clone(), &names).unwrap_or(false) {
                break;
            }
        }
        if !allowed(app.clone(), &names).unwrap_or(false) {
            return Err(
                "未授予图片访问权限；仍可粘贴图片 / Media access denied; paste remains available"
                    .into(),
            );
        }
    }
    crate::clipboard::with_android_app(app, |env, activity| {
        let uri_text = env.new_string("content://media/external/images/media")?;
        let uri = env.call_static_method(jni_str!("android/net/Uri"), jni_str!("parse"), jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"), &[JValue::Object(&uri_text)])?.l()?;
        if uri.is_null() { return Ok(Vec::new()); }
        let resolver = env.call_method(activity, jni_str!("getContentResolver"), jni_sig!("()Landroid/content/ContentResolver;"), &[])?.l()?;
        if resolver.is_null() { return Ok(Vec::new()); }
        let null = JObject::null(); let order = env.new_string("_id DESC")?;
        let cursor = env.call_method(&resolver, jni_str!("query"), jni_sig!("(Landroid/net/Uri;[Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;Ljava/lang/String;)Landroid/database/Cursor;"), &[JValue::Object(&uri), JValue::Object(&null), JValue::Object(&null), JValue::Object(&null), JValue::Object(&order)])?.l()?;
        if cursor.is_null() { return Ok(Vec::new()); }
        let result = (|| -> jni::errors::Result<Vec<Item>> {
            let id_name = env.new_string("_id")?;
            let id_column = env.call_method(&cursor, jni_str!("getColumnIndexOrThrow"), jni_sig!("(Ljava/lang/String;)I"), &[JValue::Object(&id_name)])?.i()?;
            let column_name = env.new_string("_display_name")?;
            let name_column = env.call_method(&cursor, jni_str!("getColumnIndexOrThrow"), jni_sig!("(Ljava/lang/String;)I"), &[JValue::Object(&column_name)])?.i()?;
            let mut items = Vec::new();
            while items.len() < 100 && env.call_method(&cursor, jni_str!("moveToNext"), jni_sig!("()Z"), &[])?.z()? {
                let id = env.call_method(&cursor, jni_str!("getLong"), jni_sig!("(I)J"), &[JValue::Int(id_column)])?.j()?;
                if id < 0 { continue; }
                let name = env.call_method(&cursor, jni_str!("getString"), jni_sig!("(I)Ljava/lang/String;"), &[JValue::Int(name_column)])?.l()?;
                let name = if name.is_null() { String::new() } else { env.cast_local::<JString>(name)?.try_to_string(env)? };
                let name: String = name.chars().filter(|c| !c.is_control() && *c != '/' && *c != '\\').take(100).collect();
                items.push(Item { id, name: if name.trim().is_empty() { "image".into() } else { name } });
            }
            Ok(items)
        })();
        let _ = env.call_method(&cursor, jni_str!("close"), jni_sig!("()V"), &[]); result
    }).map_err(|_| "无法读取系统媒体库 / Could not read Android media library".into())
}
/// Read only a selected MediaStore ID; the bytes are checked by shared image
/// signature and aggregate-size validation before adding to the conversation.
pub fn read(app: AndroidApp, item: Item, max_bytes: usize) -> Result<(String, Vec<u8>), String> {
    crate::clipboard::with_android_app(app, |env, activity| {
        let value = env.new_string(format!("content://media/external/images/media/{}", item.id))?;
        let uri = env
            .call_static_method(
                jni_str!("android/net/Uri"),
                jni_str!("parse"),
                jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"),
                &[JValue::Object(&value)],
            )?
            .l()?;
        if uri.is_null() { return Ok(None); }
        let resolver = env
            .call_method(
                activity,
                jni_str!("getContentResolver"),
                jni_sig!("()Landroid/content/ContentResolver;"),
                &[],
            )?
            .l()?;
        if resolver.is_null() { return Ok(None); }
        let stream = env
            .call_method(
                &resolver,
                jni_str!("openInputStream"),
                jni_sig!("(Landroid/net/Uri;)Ljava/io/InputStream;"),
                &[JValue::Object(&uri)],
            )?
            .l()?;
        if stream.is_null() { return Ok(None); }
        let data = (|| -> jni::errors::Result<Option<Vec<u8>>> {
            let buffer = env.new_byte_array(16 * 1024)?;
            let mut chunk = [0i8; 16 * 1024];
            let mut data = Vec::new();
            let mut empty_reads = 0;
            loop {
                let size = env
                    .call_method(
                        &stream,
                        jni_str!("read"),
                        jni_sig!("([B)I"),
                        &[JValue::Object(&buffer)],
                    )?
                    .i()?;
                if size == -1 {
                    break;
                }
                if size <= 0 {
                    empty_reads += 1;
                    if empty_reads >= 3 {
                        return Ok(None);
                    }
                    continue;
                }
                empty_reads = 0;
                let size = size as usize;
                if size > chunk.len() || data.len().saturating_add(size) > max_bytes {
                    return Ok(None);
                }
                buffer.get_region(env, 0, &mut chunk[..size])?;
                data.extend(chunk[..size].iter().map(|b| *b as u8));
            }
            if data.is_empty() {
                Ok(None)
            } else {
                Ok(Some(data))
            }
        })();
        let _ = env.call_method(&stream, jni_str!("close"), jni_sig!("()V"), &[]);
        data
    })
    .ok()
    .flatten()
    .map(|data| (item.name, data))
    .ok_or_else(|| {
        "无法读取所选图片（最大 10 MiB） / Cannot read selected image (max 10 MiB)".into()
    })
}
