//! Android platform clipboard bridge. No Java or Kotlin code is shipped.
use android_activity::AndroidApp;
use jni::{JValue, jni_sig, jni_str, objects::JString, refs::Global};
use std::cell::RefCell;

thread_local! { static APP: RefCell<Option<AndroidApp>> = const { RefCell::new(None) }; }
pub fn set_app(app: AndroidApp) {
    APP.with(|slot| *slot.borrow_mut() = Some(app));
}
pub fn app() -> Option<AndroidApp> {
    APP.with(|slot| slot.borrow().clone())
}
fn with_app<T>(
    callback: impl FnOnce(&mut jni::Env<'_>, &jni::objects::JObject<'_>) -> jni::errors::Result<T>,
) -> Result<T, ()> {
    with_android_app(app().ok_or(())?, callback)
}
pub(crate) fn with_android_app<T>(
    app: AndroidApp,
    callback: impl FnOnce(&mut jni::Env<'_>, &jni::objects::JObject<'_>) -> jni::errors::Result<T>,
) -> Result<T, ()> {
    // AndroidApp owns both references for the lifetime of this synchronous call.
    let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) };
    vm.attach_current_thread(|env| {
        let raw = app.activity_as_ptr() as jni::sys::jobject;
        let activity = unsafe { env.as_cast_raw::<Global<jni::objects::JObject<'_>>>(&raw)? };
        callback(env, activity.as_ref())
    })
    .map_err(|_| ())
}
pub fn write(value: &str) -> Result<(), ()> {
    with_app(|env, activity| {
        let service = env.new_string("clipboard")?;
        let manager = env
            .call_method(
                activity,
                jni_str!("getSystemService"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                &[JValue::Object(&service)],
            )?
            .l()?;
        if manager.is_null() {
            return Ok(());
        }
        let label = env.new_string("Chat")?;
        let text = env.new_string(value)?;
        let clip = env
            .call_static_method(
                jni_str!("android/content/ClipData"),
                jni_str!("newPlainText"),
                jni_sig!(
                    "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;"
                ),
                &[JValue::Object(&label), JValue::Object(&text)],
            )?
            .l()?;
        env.call_method(
            &manager,
            jni_str!("setPrimaryClip"),
            jni_sig!("(Landroid/content/ClipData;)V"),
            &[JValue::Object(&clip)],
        )?;
        Ok(())
    })
}
pub fn read() -> Result<String, ()> {
    with_app(|env, activity| {
        let service = env.new_string("clipboard")?;
        let manager = env
            .call_method(
                activity,
                jni_str!("getSystemService"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                &[JValue::Object(&service)],
            )?
            .l()?;
        if manager.is_null() {
            return Ok(String::new());
        }
        let clip = env
            .call_method(
                &manager,
                jni_str!("getPrimaryClip"),
                jni_sig!("()Landroid/content/ClipData;"),
                &[],
            )?
            .l()?;
        if clip.is_null() {
            return Ok(String::new());
        }
        let item = env
            .call_method(
                &clip,
                jni_str!("getItemAt"),
                jni_sig!("(I)Landroid/content/ClipData$Item;"),
                &[JValue::Int(0)],
            )?
            .l()?;
        if item.is_null() {
            return Ok(String::new());
        }
        let text = env
            .call_method(
                &item,
                jni_str!("getText"),
                jni_sig!("()Ljava/lang/CharSequence;"),
                &[],
            )?
            .l()?;
        if text.is_null() {
            return Ok(String::new());
        }
        let value = env
            .call_method(
                &text,
                jni_str!("toString"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        if value.is_null() {
            return Ok(String::new());
        }
        let value = env.cast_local::<JString>(value)?;
        value.try_to_string(env)
    })
}

/// Read an explicitly pasted content URI on a background thread. Android grants
/// the receiving foreground app temporary clipboard access to the URI. Only
/// image bytes are accepted later by the shared signature validator.
pub fn read_image(app: AndroidApp, max_bytes: usize) -> Result<Vec<u8>, String> {
    with_android_app(app, |env, activity| {
        let service = env.new_string("clipboard")?;
        let manager = env.call_method(activity, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[JValue::Object(&service)])?.l()?;
        if manager.is_null() { return Ok(None); }
        let clip = env.call_method(&manager, jni_str!("getPrimaryClip"), jni_sig!("()Landroid/content/ClipData;"), &[])?.l()?;
        if clip.is_null() { return Ok(None); }
        let item = env.call_method(&clip, jni_str!("getItemAt"), jni_sig!("(I)Landroid/content/ClipData$Item;"), &[JValue::Int(0)])?.l()?;
        if item.is_null() { return Ok(None); }
        let uri = env.call_method(&item, jni_str!("getUri"), jni_sig!("()Landroid/net/Uri;"), &[])?.l()?;
        if uri.is_null() { return Ok(None); }
        let scheme = env.call_method(&uri, jni_str!("getScheme"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        if scheme.is_null() { return Ok(None); }
        let scheme = env.cast_local::<JString>(scheme)?.try_to_string(env)?;
        if scheme != "content" { return Ok(None); }
        let resolver = env.call_method(activity, jni_str!("getContentResolver"), jni_sig!("()Landroid/content/ContentResolver;"), &[])?.l()?;
        if resolver.is_null() { return Ok(None); }
        let stream = env.call_method(&resolver, jni_str!("openInputStream"), jni_sig!("(Landroid/net/Uri;)Ljava/io/InputStream;"), &[JValue::Object(&uri)])?.l()?;
        if stream.is_null() { return Ok(None); }
        let data = (|| -> jni::errors::Result<Option<Vec<u8>>> {
            let buffer = env.new_byte_array(16 * 1024)?;
            let mut chunk = [0i8; 16 * 1024];
            let mut data = Vec::new();
            let mut empty_reads = 0;
            loop {
                let size = env.call_method(&stream, jni_str!("read"), jni_sig!("([B)I"), &[JValue::Object(&buffer)])?.i()?;
                if size == -1 { break; }
                if size <= 0 { empty_reads += 1; if empty_reads >= 3 { return Ok(None); } continue; }
                empty_reads = 0;
                let size = size as usize;
                if size > chunk.len() || data.len().saturating_add(size) > max_bytes { return Ok(None); }
                buffer.get_region(env, 0, &mut chunk[..size])?;
                data.extend(chunk[..size].iter().map(|b| *b as u8));
            }
            if data.is_empty() { Ok(None) } else { Ok(Some(data)) }
        })();
        let _ = env.call_method(&stream, jni_str!("close"), jni_sig!("()V"), &[]);
        data
    }).ok().flatten().ok_or_else(|| "无法读取剪贴板图片（需要允许访问，最大 10 MiB） / Cannot read clipboard image (access required; max 10 MiB)".into())
}

/// IME inset in logical pixels; NativeActivity's surface can stay full-screen
/// under Android 15 edge-to-edge even with adjustResize.
pub fn keyboard_inset() -> f32 {
    let Some(app) = app() else {
        return 0.0;
    };
    let density = app
        .config()
        .density()
        .map(|dpi| dpi as f32 / 160.0)
        .unwrap_or(1.0)
        .max(0.5);
    let fallback = || {
        let rect = app.content_rect();
        let height = app
            .native_window()
            .map(|window| window.height())
            .unwrap_or(0);
        if rect.bottom > 0 && height > rect.bottom {
            (height - rect.bottom) as f32 / density
        } else {
            0.0
        }
    };
    let result = with_android_app(app.clone(), |env, activity| {
        let version = env
            .get_static_field(
                jni_str!("android/os/Build$VERSION"),
                jni_str!("SDK_INT"),
                jni_sig!("I"),
            )?
            .i()?;
        if version < 30 {
            return Ok(None);
        }
        let window = env
            .call_method(
                activity,
                jni_str!("getWindow"),
                jni_sig!("()Landroid/view/Window;"),
                &[],
            )?
            .l()?;
        let view = env
            .call_method(
                &window,
                jni_str!("getDecorView"),
                jni_sig!("()Landroid/view/View;"),
                &[],
            )?
            .l()?;
        let insets = env
            .call_method(
                &view,
                jni_str!("getRootWindowInsets"),
                jni_sig!("()Landroid/view/WindowInsets;"),
                &[],
            )?
            .l()?;
        if insets.is_null() {
            return Ok(None);
        }
        let ime = env
            .call_static_method(
                jni_str!("android/view/WindowInsets$Type"),
                jni_str!("ime"),
                jni_sig!("()I"),
                &[],
            )?
            .i()?;
        if !env
            .call_method(
                &insets,
                jni_str!("isVisible"),
                jni_sig!("(I)Z"),
                &[JValue::Int(ime)],
            )?
            .z()?
        {
            return Ok(Some(0));
        }
        let bounds = env
            .call_method(
                &insets,
                jni_str!("getInsets"),
                jni_sig!("(I)Landroid/graphics/Insets;"),
                &[JValue::Int(ime)],
            )?
            .l()?;
        Ok(Some(
            env.get_field(&bounds, jni_str!("bottom"), jni_sig!("I"))?
                .i()?
                .max(0),
        ))
    });
    let value = result
        .ok()
        .flatten()
        .map(|px| px as f32 / density)
        .unwrap_or_else(fallback);
    if value < 80.0 { 0.0 } else { value.min(800.0) }
}
