use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use ipc_proto::types::ShmFrameDescriptor;

#[derive(Debug, thiserror::Error)]
pub enum ShmError {
    #[error("shared frame I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame byte length mismatch: expected {expected}, got {actual}")]
    SizeMismatch { expected: usize, actual: usize },
}

/// Cross-platform file-backed shared frame buffer helper.
/// On Linux/macOS/Windows production builds, swap the backing store for `memmap2` / OS shm
/// while preserving the exact `ShmFrameDescriptor` contract.
pub struct ShmFrameStore {
    base_dir: PathBuf,
}

impl ShmFrameStore {
    pub fn new(base_dir: impl Into<PathBuf>) -> Result<Self, ShmError> {
        let base_dir = base_dir.into();
        std::fs::create_dir_all(&base_dir)?;
        Ok(Self { base_dir })
    }

    pub fn write_rgba_frame(
        &self,
        key: &str,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<ShmFrameDescriptor, ShmError> {
        let expected = (width as usize) * (height as usize) * 4;
        if rgba.len() != expected {
            return Err(ShmError::SizeMismatch {
                expected,
                actual: rgba.len(),
            });
        }
        let path = self.base_dir.join(format!("{key}.rgba"));
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        f.write_all(rgba)?;
        f.flush()?;

        Ok(ShmFrameDescriptor {
            shm_key: key.to_string(),
            width,
            height,
            byte_len: expected,
            stride: width * 4,
        })
    }

    pub fn read_rgba_frame(&self, desc: &ShmFrameDescriptor) -> Result<Vec<u8>, ShmError> {
        let path = self.base_dir.join(format!("{}.rgba", desc.shm_key));
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(0))?;
        let mut buf = vec![0u8; desc.byte_len];
        f.read_exact(&mut buf)?;
        Ok(buf)
    }

    /// Uploads a shared-memory RGBA buffer into an existing `wgpu::Texture`.
    ///
    /// Written against the wgpu 23 API (`ImageCopyTexture` /
    /// `ImageDataLayout`): the workspace pins wgpu 23 because egui-wgpu 0.30
    /// depends on wgpu 23.0.0, and the shell pipeline must share egui_wgpu's
    /// exact wgpu types. (wgpu 24 renamed these to `TexelCopy*`; same
    /// semantics, different names.)
    pub fn upload_to_wgpu_texture(
        &self,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        desc: &ShmFrameDescriptor,
    ) -> Result<(), ShmError> {
        let bytes = self.read_rgba_frame(desc)?;
        queue.write_texture(
            wgpu::ImageCopyTexture {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &bytes,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(desc.stride),
                rows_per_image: Some(desc.height),
            },
            wgpu::Extent3d {
                width: desc.width,
                height: desc.height,
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }
}
