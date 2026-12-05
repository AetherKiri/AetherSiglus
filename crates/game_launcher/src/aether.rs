use crate::{nls::Nls, runtime};

use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use engine_detect::EngineKind;
use runtime::{FramebufferGame, GameKey, PointerButton};

pub struct Session {
    game: Box<dyn FramebufferGame>,
    error: CString,
}

fn save_bank(root: &Path, engine: EngineKind) -> Result<PathBuf> {
    let mut directory = root.canonicalize().context("open game directory")?;
    let components: &[&str] = match engine {
        EngineKind::Avg32 => &["savedata", "avg32"],
        EngineKind::RealLive => &["savedata_rs"],
        EngineKind::Uk2 => &["savedata", "uk2"],
        _ => bail!("no save directory for {}", engine.name()),
    };
    for component in components {
        directory.push(component);
        match std::fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("create game save directory"),
        }
        if !directory.symlink_metadata()?.file_type().is_dir() {
            bail!("game save path {} is not a directory", directory.display());
        }
    }
    for entry in std::fs::read_dir(&directory)? {
        if entry?.file_type()?.is_symlink() {
            bail!(
                "game save directory {} contains a symbolic link",
                directory.display()
            );
        }
    }
    Ok(directory)
}

fn open_game(root: &Path, engine: &str, font: Option<&Path>) -> Result<Box<dyn FramebufferGame>> {
    let kind = match engine {
        "avg32" => EngineKind::Avg32,
        "reallive" => EngineKind::RealLive,
        "uk2" => EngineKind::Uk2,
        _ => bail!("unknown VisualArts engine {engine:?}"),
    };
    if let Some(font) = font {
        static FONT: OnceLock<()> = OnceLock::new();
        if FONT.get().is_none() && game_fs::add_host_font_path(font).is_ok() {
            let _ = FONT.set(());
        }
    }
    let save_dir = save_bank(root, kind)?;
    let nls = match kind {
        EngineKind::Avg32 => avg32_nls(root),
        EngineKind::RealLive => Some(Nls::Auto),
        _ => None,
    };
    runtime::open_with_save_dir(root, kind, nls, Some(&save_dir))
}

fn avg32_nls(root: &Path) -> Option<Nls> {
    let path = engine_detect::find_case_insensitive(root, "Gameexe.ini")?;
    let bytes = game_fs::read(&path).ok()?;
    let decode = |nls: Nls| {
        nls.encoding()
            .decode_without_bom_handling_and_without_replacement(&bytes)
    };
    // A UTF-8 configuration can accompany scripts in the original encoding.
    if decode(Nls::Utf8).is_some() || decode(Nls::Sjis).is_some() {
        return None;
    }
    // GBK can map Big5 byte pairs to private-use characters even when strict
    // decoding succeeds. Require one plausible decoding before switching.
    let decodes_chinese = |nls| {
        decode(nls).is_some_and(|text| !text.contains(|ch| ('\u{e000}'..='\u{f8ff}').contains(&ch)))
    };
    match (decodes_chinese(Nls::Big5), decodes_chinese(Nls::Gbk)) {
        (true, false) => Some(Nls::Big5),
        (false, true) => Some(Nls::Gbk),
        _ => None,
    }
}

unsafe fn string<'a>(value: *const c_char) -> Option<&'a str> {
    if value.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(value) }.to_str().ok()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aether_visualarts_probe(root: *const c_char) -> u32 {
    match unsafe { string(root) }.and_then(|root| engine_detect::detect(root).ok()) {
        Some(EngineKind::Avg32) => 1,
        Some(EngineKind::RealLive) => 2,
        Some(EngineKind::Uk2) => 3,
        Some(EngineKind::Siglus) => 4,
        _ => 0,
    }
}

// The provider owns each Session and serializes its calls. Frame bytes remain
// borrowed until the next step or close. The UK2 worker never accesses Session.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn aether_visualarts_open(
    root: *const c_char,
    engine: *const c_char,
    font: *const c_char,
    error: *mut c_char,
    error_size: usize,
) -> *mut Session {
    let result = (|| {
        let root = unsafe { string(root) }.ok_or_else(|| anyhow::anyhow!("invalid game path"))?;
        let engine =
            unsafe { string(engine) }.ok_or_else(|| anyhow::anyhow!("invalid engine ID"))?;
        let font = unsafe { string(font) }
            .filter(|path| !path.is_empty())
            .map(Path::new);
        open_game(Path::new(root), engine, font)
    })();
    match result {
        Ok(game) => Box::into_raw(Box::new(Session {
            game,
            error: CString::default(),
        })),
        Err(detail) => {
            if !error.is_null() && error_size > 0 {
                let message = format!("{detail:#}").replace('\0', " ");
                let mut size = message.len().min(error_size - 1);
                while !message.is_char_boundary(size) {
                    size -= 1;
                }
                unsafe {
                    ptr::copy_nonoverlapping(message.as_ptr().cast(), error, size);
                    *error.add(size) = 0;
                }
            }
            ptr::null_mut()
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn aether_visualarts_close(session: *mut Session) {
    if !session.is_null() {
        let mut session = unsafe { Box::from_raw(session) };
        session.game.shutdown();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_step(session: &mut Session, dt_ms: u32) -> i32 {
    match session.game.step_checked(dt_ms) {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(error) => {
            session.error =
                CString::new(format!("{error:#}").replace('\0', " ")).unwrap_or_default();
            -1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_error(session: &Session) -> *const c_char {
    session.error.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_frame(
    session: &Session,
    width: &mut u32,
    height: &mut u32,
    length: &mut usize,
) -> *const u8 {
    (*width, *height) = session.game.size();
    let frame = session.game.frame();
    *length = frame.len();
    frame.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_pause(session: &mut Session, paused: bool) {
    session.game.pause(paused);
    siglus_scene_vm::aether_audio_bridge::set_host_paused(paused);
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_move(session: &mut Session, x: i32, y: i32) {
    session.game.pointer_move(x, y);
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_button(
    session: &mut Session,
    right: bool,
    pressed: bool,
    cancelled: bool,
) {
    let button = if right {
        PointerButton::Right
    } else {
        PointerButton::Left
    };
    if cancelled {
        session.game.cancel_pointer(button);
    } else {
        session.game.pointer_button(button, pressed);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_wheel(session: &mut Session, up: bool) {
    session.game.wheel(up);
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_key(session: &mut Session, vk: u32, pressed: bool) {
    if let Some(key) = GameKey::from_virtual_key(vk) {
        session.game.key(key, pressed);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_text(session: &mut Session, codepoint: u32) {
    if let Some(character) = char::from_u32(codepoint) {
        session.game.text(character.encode_utf8(&mut [0; 4]));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_cursor_visible(session: &Session) -> bool {
    session.game.cursor_visible()
}

#[unsafe(no_mangle)]
pub extern "C" fn aether_visualarts_text_input_active(session: &Session) -> bool {
    session.game.text_input_active()
}
