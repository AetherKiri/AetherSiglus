#![cfg(all(feature = "host-storage", not(target_arch = "wasm32")))]
#[path = "support/scene_fixture.rs"]
mod scene_fixture;
use scene_fixture::{Code, gameexe, scene_chunk, scene_pack};
use siglus_scene_vm::{
    host::{SiglusHost, SiglusHostConfig},
    render::Renderer,
};
use std::{
    fs,
    path::PathBuf,
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
};

use siglus_scene_vm::storage::{
    self, Directory, Metadata, RemoteStorage, service::AssetReader, vfs::VfsProvider,
};

struct Memory(Vec<u8>);
impl AssetReader for Memory {
    fn len(&self) -> storage::Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn read_at(&self, offset: u64, out: &mut [u8]) -> storage::Result<usize> {
        let src = self.0.get(offset as usize..).unwrap_or_default();
        let n = src.len().min(out.len());
        out[..n].copy_from_slice(&src[..n]);
        Ok(n)
    }
}

struct Files(PathBuf);
impl VfsProvider for Files {
    fn kind(&self) -> &'static str {
        "host"
    }
    fn read(&self, path: &str) -> storage::Result<Vec<u8>> {
        fs::read(self.0.join(path)).map_err(|_| storage::Error::NotFound)
    }
    fn open(&self, path: &str) -> storage::Result<Arc<dyn AssetReader>> {
        Ok(Arc::new(Memory(self.read(path)?)))
    }
    fn exists(&self, path: &str) -> bool {
        self.0.join(path).exists()
    }
    fn list_dir(&self, path: &str) -> storage::Result<Vec<String>> {
        Ok(fs::read_dir(self.0.join(path))
            .map_err(|_| storage::Error::NotFound)?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect())
    }
}
impl RemoteStorage for Files {
    fn origin(&self) -> &str {
        "host"
    }
    fn metadata(&self, path: &str) -> storage::Result<Metadata> {
        let m = fs::metadata(self.0.join(path)).map_err(|_| storage::Error::NotFound)?;
        Ok(Metadata {
            directory: m.is_dir(),
            len: m.len(),
        })
    }
}

struct Project {
    base: PathBuf,
}

impl Project {
    fn new(start: Vec<u8>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "siglus-host-storage-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let project = Self { base };
        fs::create_dir_all(project.game()).unwrap();
        let menu = Code::default().line(7).eof();
        fs::write(
            project.game().join("Scene.pck"),
            scene_pack(&[
                ("start", scene_chunk(&start, &[])),
                ("menu", scene_chunk(&menu, &[])),
            ]),
        )
        .unwrap();
        fs::write(project.game().join("Gameexe.dat"), gameexe(1280, "menu")).unwrap();
        project
    }

    fn game(&self) -> PathBuf {
        self.base.join("game")
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
#[ignore = "requires a GPU adapter"]
fn sessions_keep_saves_in_the_host_directory() -> anyhow::Result<()> {
    let first = Project::new(Code::default().line(1).eof());
    let other = Project::new(Code::default().line(2).eof());
    let create = |project: &Project| {
        let renderer = pollster::block_on(Renderer::new_offscreen(320, 180, 1.0))?;
        let files = Directory::from_provider(Arc::new(Files(project.game())))?;
        SiglusHost::new_with_resources(
            SiglusHostConfig::new(project.game()),
            renderer,
            files,
            &project.base.join("user"),
        )
    };
    let mut a = create(&first)?;
    let mut b = create(&other)?;
    a.mouse_move(40.0, 24.0);
    a.step(16)?;
    a.vm_mut().ctx.globals.syscom.total_play_time = 9876;
    a.try_save_before_exit()?;
    assert!(!first.game().join("savedata").exists());
    assert!(first.base.join("user/global.sav").is_file());
    drop(a);
    let mut reopened = create(&first)?;
    assert_eq!(reopened.vm_mut().ctx.globals.syscom.total_play_time, 9876);
    assert_ne!(b.vm_mut().ctx.globals.syscom.total_play_time, 9876);
    b.step(16)?;
    b.try_save_before_exit()?;
    assert!(other.base.join("user/global.sav").is_file());
    Ok(())
}
