// Adapted from phonewave's screen-record (services/screen/screen-record/src/capture.rs),
// https://github.com/denialwm/phonewave, MIT licensed. The GPU half (DMA-BUF
// import, box-filter scaling, NV12 into the encoder's buffers) is unchanged;
// the ffmpeg and constant-rate recording loop is replaced by `stream` below,
// which sends each frame as soon as it is coded.

//! The GPU path: `ext-image-copy-capture-v1` into DMA-BUFs, scaled on the
//! GPU, encoded by the SoC's H.264 encoder or, read back, by OpenH264.

use std::error::Error;
use std::ffi::c_void;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::time::Duration;

use gbm::{AsRaw, BufferObject, BufferObjectFlags, Format, Modifier};
use glow::HasContext;
use khronos_egl as egl;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1, ext_output_image_capture_source_manager_v1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1 as frame_v1, ext_image_copy_capture_manager_v1,
    ext_image_copy_capture_session_v1 as session_v1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
};

use super::v4l2;

const RENDER_NODE: &str = "/dev/dri/renderD128";
const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const R8: u32 = u32::from_le_bytes(*b"R8  ");
const GR88: u32 = u32::from_le_bytes(*b"GR88");

const EGL_PLATFORM_GBM_KHR: egl::Enum = 0x31D7;
const EGL_LINUX_DMA_BUF_EXT: egl::Enum = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: egl::Attrib = 0x3271;
/// (fd, offset, pitch, modifier lo, modifier hi) attributes of planes 0 to 3.
const EGL_PLANE_ATTRIBUTES: [[egl::Attrib; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

#[derive(Default)]
struct Constraints {
    size: Option<(u32, u32)>,
    modifiers: Vec<u64>,
}

enum FrameResult {
    Ready(Option<u64>),
    Failed(WEnum<frame_v1::FailureReason>),
}

#[derive(Default)]
struct OutputInfo {
    name: String,
    transform: u32,
}

#[derive(Default)]
struct State {
    outputs: Vec<OutputInfo>,
    pending: Constraints,
    constraints: Option<Constraints>,
    constraints_changed: bool,
    stopped: bool,
    presented: Option<u64>,
    frame: Option<FrameResult>,
}

/// One capture target: a GBM allocation shared with Denial as a wl_buffer
/// and sampled here through an EGLImage.
struct CaptureBuffer {
    wl_buffer: wl_buffer::WlBuffer,
    image: egl::Image,
    texture: glow::Texture,
    _bo: BufferObject<()>,
}

/// Where scaled frames are drawn: one framebuffer read back into memory, or
/// the hardware encoder's NV12 buffers.
enum Targets {
    Readback(glow::Framebuffer),
    Nv12(Vec<Nv12Target>),
}

/// One encoder buffer: framebuffers on its luma plane and on its
/// interleaved chroma plane.
struct Nv12Target {
    luma: glow::Framebuffer,
    chroma: glow::Framebuffer,
}

/// A frame on its way to the encoder: read-back pixels, or the index of an
/// encoder buffer drawn on the GPU.
enum Image {
    Pixels(Vec<u8>),
    Slot(usize),
}

struct Gpu {
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    gl: glow::Context,
    image_target_texture: extern "system" fn(u32, *const c_void),
    gbm: gbm::Device<File>,
    tap_offset: glow::UniformLocation,
    conversion: glow::UniformLocation,
    width: u32,
    height: u32,
    targets: Targets,
    /// CHROMA, or CHROMA_SWAPPED where this driver needs it.
    chroma: [f32; 16],
}

const VERTEX_SHADER: &str = r#"#version 300 es
out highp vec2 uv;
void main() {
    vec2 p = vec2(float((gl_VertexID & 1) << 2), float((gl_VertexID & 2) << 1));
    uv = p * 0.5;
    gl_Position = vec4(p - 1.0, 0.0, 1.0);
}
"#;

// Four bilinear taps a quarter output pixel from the centre average a
// footprint about one output pixel wide, which keeps small text legible
// at a 3x reduction where a single tap would alias. `conversion` turns the
// average into the target's channels.
const FRAGMENT_SHADER: &str = r#"#version 300 es
precision highp float;
uniform sampler2D source;
uniform vec2 tap_offset;
uniform mat4 conversion;
in vec2 uv;
out vec4 colour;
void main() {
    vec3 sum = texture(source, uv + vec2(-tap_offset.x, -tap_offset.y)).rgb
             + texture(source, uv + vec2(tap_offset.x, -tap_offset.y)).rgb
             + texture(source, uv + vec2(-tap_offset.x, tap_offset.y)).rgb
             + texture(source, uv + vec2(tap_offset.x, tap_offset.y)).rgb;
    colour = conversion * vec4(sum * 0.25, 1.0);
}
"#;

/// Row-major conversions of (R, G, B, 1).
const RGB: [f32; 16] = [
    1.0, 0.0, 0.0, 0.0, //
    0.0, 1.0, 0.0, 0.0, //
    0.0, 0.0, 1.0, 0.0, //
    0.0, 0.0, 0.0, 1.0,
];
const KR: f32 = 0.2126;
const KB: f32 = 0.0722;
const KG: f32 = 1.0 - KR - KB;
/// Limited-range BT.709, the colour the encoder signals.
const LUMA_SCALE: f32 = 219.0 / 255.0;
const CHROMA_SCALE: f32 = 224.0 / 255.0;
const LUMA_BLACK: f32 = 16.0 / 255.0;
const CHROMA_ZERO: f32 = 128.0 / 255.0;
const LUMA: [f32; 16] = [
    KR * LUMA_SCALE,
    KG * LUMA_SCALE,
    KB * LUMA_SCALE,
    LUMA_BLACK, //
    0.0,
    0.0,
    0.0,
    0.0, //
    0.0,
    0.0,
    0.0,
    0.0, //
    0.0,
    0.0,
    0.0,
    1.0,
];
/// Cb into red and Cr into green: NV12's chroma bytes in GR88 order.
const CHROMA: [f32; 16] = [
    -KR / (2.0 - 2.0 * KB) * CHROMA_SCALE,
    -KG / (2.0 - 2.0 * KB) * CHROMA_SCALE,
    0.5 * CHROMA_SCALE,
    CHROMA_ZERO,
    0.5 * CHROMA_SCALE,
    -KG / (2.0 - 2.0 * KR) * CHROMA_SCALE,
    -KB / (2.0 - 2.0 * KR) * CHROMA_SCALE,
    CHROMA_ZERO,
    0.0,
    0.0,
    0.0,
    0.0, //
    0.0,
    0.0,
    0.0,
    1.0,
];

/// CHROMA with Cr into red and Cb into green, for drivers that lay GR88 out
/// the other way round (red in the high byte): found by `chroma_order`.
const CHROMA_SWAPPED: [f32; 16] = {
    let mut m = CHROMA;
    let mut i = 0;
    while i < 4 {
        let t = m[i];
        m[i] = m[4 + i];
        m[4 + i] = t;
        i += 1;
    }
    m
};

/// DMA_BUF_IOCTL_SYNC and its flags.
const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
const DMA_BUF_SYNC_READ: u64 = 1;
const DMA_BUF_SYNC_END: u64 = 4;

impl Gpu {
    /// A GPU that scales to `width`x`height`, into the encoder buffers in
    /// `nv12` or else into a framebuffer it reads back.
    fn new(
        width: u32,
        height: u32,
        nv12: Option<(&[OwnedFd], v4l2::Layout)>,
    ) -> Result<Self, Box<dyn Error>> {
        let node = File::options().read(true).write(true).open(RENDER_NODE)?;
        let gbm = gbm::Device::new(node)?;
        // SAFETY: loads the system EGL library; all later calls go through it.
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required()? };
        // SAFETY: the GBM device outlives this display (both live in `Gpu`).
        let display = unsafe {
            egl.get_platform_display(
                EGL_PLATFORM_GBM_KHR,
                gbm.as_raw() as *mut c_void,
                &[egl::ATTRIB_NONE],
            )?
        };
        egl.initialize(display)?;
        egl.bind_api(egl::OPENGL_ES_API)?;
        // EGL_KHR_no_config_context and EGL_KHR_surfaceless_context: all
        // rendering goes to framebuffer objects.
        // SAFETY: a null config is EGL_NO_CONFIG_KHR.
        let config = unsafe { egl::Config::from_ptr(std::ptr::null_mut()) };
        let context = egl.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE],
        )?;
        egl.make_current(display, None, None, Some(context))?;
        // SAFETY: the context is current and the loader returns its entry points.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |function| function as *const c_void)
            })
        };
        let image_target_texture = egl
            .get_proc_address("glEGLImageTargetTexture2DOES")
            .ok_or("glEGLImageTargetTexture2DOES is unavailable")?;
        // SAFETY: the extension entry point has this GLES signature.
        let image_target_texture: extern "system" fn(u32, *const c_void) =
            unsafe { std::mem::transmute(image_target_texture) };

        // SAFETY: the context is current; every object belongs to it.
        let (tap_offset, conversion, readback) = unsafe {
            let program = gl.create_program()?;
            for (kind, source) in [
                (glow::VERTEX_SHADER, VERTEX_SHADER),
                (glow::FRAGMENT_SHADER, FRAGMENT_SHADER),
            ] {
                let shader = gl.create_shader(kind)?;
                gl.shader_source(shader, source);
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    return Err(gl.get_shader_info_log(shader).into());
                }
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                return Err(gl.get_program_info_log(program).into());
            }
            gl.use_program(Some(program));
            let tap_offset = gl
                .get_uniform_location(program, "tap_offset")
                .ok_or("tap_offset uniform missing")?;
            let conversion = gl
                .get_uniform_location(program, "conversion")
                .ok_or("conversion uniform missing")?;
            gl.bind_vertex_array(Some(gl.create_vertex_array()?));
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            // The program and vertex array stay bound for the context's
            // lifetime.
            let readback = if nv12.is_none() {
                let target = gl.create_renderbuffer()?;
                gl.bind_renderbuffer(glow::RENDERBUFFER, Some(target));
                gl.renderbuffer_storage(
                    glow::RENDERBUFFER,
                    glow::RGBA8,
                    width as i32,
                    height as i32,
                );
                let framebuffer = gl.create_framebuffer()?;
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                gl.framebuffer_renderbuffer(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::RENDERBUFFER,
                    Some(target),
                );
                if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                    return Err("output framebuffer is incomplete".into());
                }
                Some(framebuffer)
            } else {
                None
            };
            (tap_offset, conversion, readback)
        };
        let mut gpu = Self {
            egl,
            display,
            gl,
            image_target_texture,
            gbm,
            tap_offset,
            conversion,
            width,
            height,
            targets: Targets::Nv12(Vec::new()),
            chroma: CHROMA,
        };
        gpu.targets = match (readback, nv12) {
            (Some(framebuffer), _) => Targets::Readback(framebuffer),
            (None, Some((buffers, layout))) => Targets::Nv12(
                buffers
                    .iter()
                    .map(|fd| gpu.nv12_target(fd, layout))
                    .collect::<Result<_, _>>()?,
            ),
            (None, None) => unreachable!("a readback target exists without NV12 buffers"),
        };
        if let (Targets::Nv12(targets), Some((buffers, layout))) = (&gpu.targets, nv12)
            && let (Some(target), Some(fd)) = (targets.first(), buffers.first())
        {
            let chroma = gpu.chroma_order(target, fd, layout);
            gpu.chroma = chroma;
        }
        Ok(gpu)
    }

    /// Which way round this driver writes NV12's chroma bytes through a
    /// GR88 target. By the DRM fourcc, red is the low byte (Cb, as NV12
    /// wants); a driver that disagrees gives the picture red and blue
    /// swapped. So: draw pure red into an encoder buffer and read the bytes
    /// back (Cb about 102, Cr about 240). LEAPD_CHROMA=normal|swap decides
    /// instead.
    fn chroma_order(&self, target: &Nv12Target, fd: &OwnedFd, layout: v4l2::Layout) -> [f32; 16] {
        // A per-phone answer, if someone wrote one: LEAPD_CHROMA, or the
        // file ~/.config/leapd/chroma (`swap` or `normal`).
        let file = std::env::var_os("HOME")
            .map(|home| std::path::PathBuf::from(home).join(".config/leapd/chroma"))
            .and_then(|path| std::fs::read_to_string(path).ok());
        let chosen = std::env::var("LEAPD_CHROMA")
            .ok()
            .or(file)
            .map(|value| value.trim().to_ascii_lowercase());
        match chosen.as_deref() {
            Some("swap") => {
                crate::log("chroma: swapping Cb and Cr, as configured");
                return CHROMA_SWAPPED;
            }
            Some("normal") => return CHROMA,
            _ => {}
        }
        match self.probe_chroma(target, fd, layout) {
            Ok((first, second)) if first > second.saturating_add(64) => {
                crate::log(&format!(
                    "this GPU writes GR88 with red high (chroma bytes {first}, {second} for red): swapping Cb and Cr"
                ));
                CHROMA_SWAPPED
            }
            Ok((first, second)) if second > first.saturating_add(64) => CHROMA,
            Ok((first, second)) => {
                crate::log(&format!("chroma check inconclusive (bytes {first}, {second}); assuming NV12 order"));
                CHROMA
            }
            Err(error) => {
                crate::log(&format!("chroma check failed ({error}); assuming NV12 order"));
                CHROMA
            }
        }
    }

    /// Draws pure red through the chroma conversion into `target` and
    /// returns the plane's first two bytes as they lie in memory.
    fn probe_chroma(
        &self,
        target: &Nv12Target,
        fd: &OwnedFd,
        layout: v4l2::Layout,
    ) -> Result<(u8, u8), Box<dyn Error>> {
        // SAFETY: the context is current; the texture is ours and deleted
        // before returning.
        unsafe {
            let texture = self.gl.create_texture()?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::NEAREST as i32);
            self.gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::NEAREST as i32);
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                1,
                1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&[255, 0, 0, 255])),
            );
            self.draw(texture, target.chroma, layout.width / 2, layout.height / 2, &CHROMA);
            self.gl.finish();
            self.gl.delete_texture(texture);
        }
        let offset = layout.chroma_offset as usize;
        let length = offset + 2;
        // SAFETY: maps the start of the encoder buffer read-only and unmaps
        // it below; the device isn't using it yet.
        unsafe {
            let pointer = libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            );
            if pointer == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error().into());
            }
            let mut sync = DMA_BUF_SYNC_READ;
            libc::ioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC, &mut sync);
            let bytes = std::slice::from_raw_parts(pointer as *const u8, length);
            let pair = (bytes[offset], bytes[offset + 1]);
            let mut sync = DMA_BUF_SYNC_READ | DMA_BUF_SYNC_END;
            libc::ioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC, &mut sync);
            libc::munmap(pointer, length);
            Ok(pair)
        }
    }

    /// Imports a DMA-BUF image as a texture.
    fn import(
        &self,
        attributes: &[egl::Attrib],
    ) -> Result<(egl::Image, glow::Texture), Box<dyn Error>> {
        // SAFETY: EGL dups the plane fds; null context and buffer are what
        // EGL_LINUX_DMA_BUF_EXT requires.
        let image = self.egl.create_image(
            self.display,
            unsafe { egl::Context::from_ptr(egl::NO_CONTEXT) },
            EGL_LINUX_DMA_BUF_EXT,
            unsafe { egl::ClientBuffer::from_ptr(std::ptr::null_mut()) },
            attributes,
        )?;
        // SAFETY: the context is current and `image` is a live EGLImage.
        let texture = unsafe {
            let texture = self.gl.create_texture()?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for (parameter, value) in [
                (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
            ] {
                self.gl
                    .tex_parameter_i32(glow::TEXTURE_2D, parameter, value as i32);
            }
            (self.image_target_texture)(glow::TEXTURE_2D, image.as_ptr());
            if self.gl.get_error() != glow::NO_ERROR {
                let _ = self.egl.destroy_image(self.display, image);
                return Err("could not bind a DMA-BUF image as a texture".into());
            }
            texture
        };
        Ok((image, texture))
    }

    fn nv12_target(
        &self,
        fd: &OwnedFd,
        layout: v4l2::Layout,
    ) -> Result<Nv12Target, Box<dyn Error>> {
        let plane = |format: u32, width: u32, height: u32, offset: u32| {
            let [fd_key, offset_key, pitch_key, low_key, high_key] = EGL_PLANE_ATTRIBUTES[0];
            let (_, texture) = self.import(&[
                egl::WIDTH as egl::Attrib,
                width as egl::Attrib,
                egl::HEIGHT as egl::Attrib,
                height as egl::Attrib,
                EGL_LINUX_DRM_FOURCC_EXT,
                format as egl::Attrib,
                fd_key,
                fd.as_raw_fd() as egl::Attrib,
                offset_key,
                offset as egl::Attrib,
                pitch_key,
                layout.stride as egl::Attrib,
                // DRM_FORMAT_MOD_LINEAR
                low_key,
                0,
                high_key,
                0,
                egl::ATTRIB_NONE,
            ])?;
            // SAFETY: the context is current and the texture is ours.
            let framebuffer = unsafe {
                let framebuffer = self.gl.create_framebuffer()?;
                self.gl
                    .bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                self.gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(texture),
                    0,
                );
                if self.gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE
                {
                    return Err::<_, Box<dyn Error>>(
                        "an encoder buffer cannot be rendered to".into(),
                    );
                }
                framebuffer
            };
            Ok(framebuffer)
        };
        Ok(Nv12Target {
            luma: plane(R8, layout.width, layout.height, 0)?,
            chroma: plane(
                GR88,
                layout.width / 2,
                layout.height / 2,
                layout.chroma_offset,
            )?,
        })
    }

    fn create_buffer(
        &self,
        constraints: &Constraints,
        dmabuf: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        qh: &QueueHandle<State>,
    ) -> Result<CaptureBuffer, Box<dyn Error>> {
        let (width, height) = constraints.size.ok_or("Denial sent no buffer size")?;
        let bo = if constraints.modifiers.is_empty() {
            self.gbm.create_buffer_object::<()>(
                width,
                height,
                Format::Xrgb8888,
                BufferObjectFlags::RENDERING,
            )?
        } else {
            self.gbm.create_buffer_object_with_modifiers2::<()>(
                width,
                height,
                Format::Xrgb8888,
                constraints
                    .modifiers
                    .iter()
                    .map(|&modifier| Modifier::from(modifier)),
                BufferObjectFlags::RENDERING,
            )?
        };
        let modifier: u64 = bo.modifier().into();
        let planes = bo.plane_count() as usize;
        if planes > EGL_PLANE_ATTRIBUTES.len() {
            return Err(format!("{planes}-plane buffers are unsupported").into());
        }
        let fds = (0..planes)
            .map(|plane| bo.fd_for_plane(plane as i32))
            .collect::<Result<Vec<OwnedFd>, _>>()?;

        let params = dmabuf.create_params(qh, ());
        let mut attributes = vec![
            egl::WIDTH as egl::Attrib,
            width as egl::Attrib,
            egl::HEIGHT as egl::Attrib,
            height as egl::Attrib,
            EGL_LINUX_DRM_FOURCC_EXT,
            XRGB8888 as egl::Attrib,
        ];
        for (plane, fd) in fds.iter().enumerate() {
            let offset = bo.offset(plane as i32);
            let stride = bo.stride_for_plane(plane as i32);
            params.add(
                fd.as_fd(),
                plane as u32,
                offset,
                stride,
                (modifier >> 32) as u32,
                modifier as u32,
            );
            let [fd_key, offset_key, pitch_key, low_key, high_key] = EGL_PLANE_ATTRIBUTES[plane];
            attributes.extend([
                fd_key,
                fd.as_raw_fd() as egl::Attrib,
                offset_key,
                offset as egl::Attrib,
                pitch_key,
                stride as egl::Attrib,
                low_key,
                (modifier & 0xffff_ffff) as egl::Attrib,
                high_key,
                (modifier >> 32) as egl::Attrib,
            ]);
        }
        attributes.push(egl::ATTRIB_NONE);
        let wl_buffer = params.create_immed(
            width as i32,
            height as i32,
            XRGB8888,
            zwp_linux_buffer_params_v1::Flags::empty(),
            qh,
            (),
        );
        params.destroy();

        let (image, texture) = self.import(&attributes)?;
        crate::log(&format!("capture buffer {width}x{height} modifier {modifier:#x}"));
        Ok(CaptureBuffer {
            wl_buffer,
            image,
            texture,
            _bo: bo,
        })
    }

    fn destroy_buffer(&self, buffer: CaptureBuffer) {
        // SAFETY: the context is current; the texture and image are ours.
        unsafe { self.gl.delete_texture(buffer.texture) };
        let _ = self.egl.destroy_image(self.display, buffer.image);
        buffer.wl_buffer.destroy();
    }

    /// Draws `source` scaled into `framebuffer`, `width`x`height`.
    fn draw(
        &self,
        source: glow::Texture,
        framebuffer: glow::Framebuffer,
        width: u32,
        height: u32,
        conversion: &[f32; 16],
    ) {
        // SAFETY: the context is current; all objects belong to it.
        unsafe {
            self.gl
                .bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            self.gl.viewport(0, 0, width as i32, height as i32);
            self.gl.uniform_2_f32(
                Some(&self.tap_offset),
                0.25 / width as f32,
                0.25 / height as f32,
            );
            self.gl
                .uniform_matrix_4_f32_slice(Some(&self.conversion), true, conversion);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(source));
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }

    /// Scales `buffer` into `image`. An encoder buffer is complete on return.
    fn scale(&self, buffer: &CaptureBuffer, image: &mut Image) {
        let (width, height) = (self.width, self.height);
        match (&self.targets, image) {
            (Targets::Readback(framebuffer), Image::Pixels(pixels)) => {
                self.draw(buffer.texture, *framebuffer, width, height, &RGB);
                // SAFETY: the context is current and `pixels` holds
                // width*height RGBA.
                unsafe {
                    self.gl.read_pixels(
                        0,
                        0,
                        width as i32,
                        height as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(pixels)),
                    );
                }
            }
            (Targets::Nv12(targets), Image::Slot(index)) => {
                let target = &targets[*index];
                self.draw(buffer.texture, target.luma, width, height, &LUMA);
                self.draw(
                    buffer.texture,
                    target.chroma,
                    width / 2,
                    height / 2,
                    &self.chroma,
                );
                // SAFETY: the context is current.
                unsafe { self.gl.finish() };
            }
            _ => unreachable!("an image of another target kind"),
        }
    }

}

/// Streams the picked output until the viewer leaves (`Ended`) or the
/// picture changes size (`Restart`). An `Err` means this path cannot run
/// here (no render node, no DMA-BUF capture): the caller falls back to
/// shared memory.
pub fn stream(
    session: &leap_proto::SessionInfo,
    options: &leap_proto::MirrorOptions,
    stream: &mut super::Stream,
) -> anyhow::Result<super::Outcome> {
    use anyhow::Context;
    use super::{Outcome, Transform, monotonic_ns, scaled_size};
    use super::software::{Converter, PixelOrder, SoftwareEncoder};

    // Fail fast, before talking to the compositor, where there is no GPU.
    File::options()
        .read(true)
        .write(true)
        .open(RENDER_NODE)
        .with_context(|| format!("cannot open {RENDER_NODE}"))?;

    let connection = super::connect(session)?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let qh = queue.handle();
    let dmabuf: zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 = globals.bind(&qh, 3..=4, ())?;
    let sources: ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 =
        globals.bind(&qh, 1..=1, ()).context("no ext-output-image-capture-source")?;
    let copier: ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1 =
        globals.bind(&qh, 1..=1, ()).context("no ext-image-copy-capture")?;
    let mut state = State::default();
    let outputs: Vec<wl_output::WlOutput> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|global| global.interface == "wl_output")
            .enumerate()
            .map(|(index, global)| {
                state.outputs.push(OutputInfo::default());
                globals.registry().bind::<wl_output::WlOutput, _, _>(
                    global.name,
                    global.version.min(4),
                    &qh,
                    index,
                )
            })
            .collect()
    });
    if outputs.is_empty() {
        anyhow::bail!("the compositor has no outputs");
    }
    queue.roundtrip(&mut state)?;
    let index = pick_output(&state.outputs);
    let source = sources.create_source(&outputs[index], &qh, ());
    let capture = copier.create_session(
        &source,
        ext_image_copy_capture_manager_v1::Options::empty(),
        &qh,
        (),
    );

    // Denial offers capture only while the output is powered.
    let constraints = loop {
        queue.blocking_dispatch(&mut state)?;
        if let Some(constraints) = state.constraints.take() {
            break constraints;
        }
        if state.stopped {
            stream.screen_off();
            capture.destroy();
            for _ in 0..4 {
                if stream.stopped() {
                    return Ok(Outcome::Ended);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            return Ok(Outcome::Restart);
        }
    };
    state.constraints_changed = false;
    let (source_width, source_height) = constraints
        .size
        .context("the compositor sent no buffer size")?;
    let (width, height) = scaled_size(source_width, source_height, options.size);
    let fps = options.fps.clamp(1, 240);
    let bitrate = options.bitrate.clamp(500_000, 100_000_000);

    let hardware = (!options.software)
        .then(v4l2::find_h264_encoder)
        .flatten()
        .and_then(|device| {
            v4l2::Encoder::open(&device, width, height, fps, bitrate)
                .inspect_err(|error| {
                    crate::log(&format!("{} does not encode: {error}", device.display()))
                })
                .ok()
                .map(|opened| (device, opened))
        });
    let gpu = Gpu::new(
        width,
        height,
        hardware
            .as_ref()
            .map(|(_, (_, buffers, layout))| (buffers.as_slice(), *layout)),
    )
    .map_err(|error| anyhow::anyhow!("GPU: {error}"))?;
    let buffers = [
        gpu.create_buffer(&constraints, &dmabuf, &qh)
            .map_err(|error| anyhow::anyhow!("capture buffer: {error}"))?,
        gpu.create_buffer(&constraints, &dmabuf, &qh)
            .map_err(|error| anyhow::anyhow!("capture buffer: {error}"))?,
    ];

    enum Coder {
        Hardware {
            encoder: v4l2::Encoder,
            slots: usize,
            free: Vec<usize>,
            next: usize,
        },
        Software {
            encoder: SoftwareEncoder,
            converter: Converter,
            pixels: Vec<u8>,
        },
    }
    let (mut coder, name) = match hardware {
        Some((device, (encoder, inputs, _))) => (
            Coder::Hardware {
                encoder,
                slots: inputs.len(),
                free: (0..inputs.len()).rev().collect(),
                next: 0,
            },
            format!("{} (GPU)", device.display()),
        ),
        None => (
            Coder::Software {
                encoder: SoftwareEncoder::new(width, height, fps, bitrate)?,
                // Read-back rows are top-down and upright already.
                converter: Converter::new(
                    width,
                    height,
                    width * 4,
                    Transform::Normal,
                    false,
                    PixelOrder::Rgbx,
                    width,
                    height,
                ),
                pixels: vec![0u8; width as usize * height as usize * 4],
            },
            "openh264 (GPU)".to_owned(),
        ),
    };
    stream.set_transform(Transform::from_wayland(state.outputs[index].transform));
    if !stream.config(width, height, &name) {
        return Ok(Outcome::Ended);
    }

    let outcome = (|| -> anyhow::Result<Outcome> {
    let period_ns = 1_000_000_000 / fps as u64;
    let mut next_ns = monotonic_ns();
    let mut next_buffer = 0;
    let mut failed = 0u64;
    loop {
        if stream.stopped() {
            return Ok(Outcome::Ended);
        }
        if state.constraints_changed {
            return Ok(Outcome::Restart);
        }
        stream.set_transform(Transform::from_wayland(state.outputs[index].transform));
        let now = monotonic_ns();
        if now < next_ns {
            std::thread::sleep(Duration::from_nanos(next_ns - now));
        }
        if stream.congested() {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        next_ns = monotonic_ns() + period_ns;

        let buffer = &buffers[next_buffer];
        next_buffer ^= 1;
        let (buffer_width, buffer_height) = constraints.size.expect("buffer size");
        state.frame = None;
        let frame = capture.create_frame(&qh, ());
        frame.attach_buffer(&buffer.wl_buffer);
        frame.damage_buffer(0, 0, buffer_width as i32, buffer_height as i32);
        frame.capture();
        // Denial answers on the output's next presentation, which on a still
        // screen may be a while: wake to notice a viewer leaving.
        let result = loop {
            connection.flush()?;
            if let Some(guard) = queue.prepare_read() {
                let mut poll = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                if unsafe { libc::poll(&mut poll, 1, 200) } > 0 {
                    let _ = guard.read();
                }
            }
            queue.dispatch_pending(&mut state)?;
            if let Some(result) = state.frame.take() {
                break Some(result);
            }
            if stream.stopped() || state.stopped {
                break None;
            }
        };
        frame.destroy();
        let presented = match result {
            Some(FrameResult::Ready(presented)) => presented.unwrap_or_else(monotonic_ns),
            Some(FrameResult::Failed(WEnum::Value(frame_v1::FailureReason::BufferConstraints))) => {
                return Ok(Outcome::Restart);
            }
            Some(FrameResult::Failed(WEnum::Value(frame_v1::FailureReason::Stopped))) | None
                if !stream.stopped() =>
            {
                // The screen went off; a new session waits for it.
                stream.screen_off();
                std::thread::sleep(Duration::from_millis(250));
                return Ok(Outcome::Restart);
            }
            None => return Ok(Outcome::Ended),
            Some(FrameResult::Failed(reason)) => {
                failed += 1;
                if failed % 60 == 1 {
                    crate::log(&format!("frame failed: {reason:?}"));
                }
                continue;
            }
        };

        let mut bitstream = Vec::new();
        match &mut coder {
            Coder::Hardware {
                encoder,
                slots,
                free,
                next,
            } => {
                // An input the device still holds is waited for.
                let slot = match free.pop() {
                    Some(slot) => slot,
                    None => {
                        let slot = *next % *slots;
                        *next += 1;
                        encoder.reclaim(slot, &mut bitstream, &mut |done| free.push(done))?;
                        free.retain(|&other| other != slot);
                        slot
                    }
                };
                gpu.scale(buffer, &mut Image::Slot(slot));
                if stream.wants_key() {
                    encoder.force_key_frame();
                }
                encoder.encode_now(slot, &mut bitstream, &mut |done| {
                    if !free.contains(&done) {
                        free.push(done)
                    }
                })?;
            }
            Coder::Software {
                encoder,
                converter,
                pixels,
            } => {
                let mut image = Image::Pixels(std::mem::take(pixels));
                gpu.scale(buffer, &mut image);
                let Image::Pixels(read) = image else {
                    unreachable!()
                };
                if stream.wants_key() {
                    encoder.force_key_frame();
                }
                bitstream = encoder.encode(converter.convert(&read))?;
                *pixels = read;
            }
        }
        if !stream.frame(presented, bitstream) {
            return Ok(Outcome::Ended);
        }
    }
    })();
    for buffer in buffers {
        gpu.destroy_buffer(buffer);
    }
    capture.destroy();
    source.destroy();
    outcome
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // screen-record lived for one recording; leap sets up again on every
        // rotation, so give the display back.
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.terminate(self.display);
    }
}

/// The output to mirror: `LEAP_OUTPUT`, else the built-in panel, else the
/// first.
fn pick_output(outputs: &[OutputInfo]) -> usize {
    if let Ok(wanted) = std::env::var("LEAP_OUTPUT")
        && let Some(index) = outputs.iter().position(|output| output.name == wanted)
    {
        return index;
    }
    outputs
        .iter()
        .position(|output| {
            ["DSI-", "eDP-", "LVDS-"]
                .iter()
                .any(|prefix| output.name.starts_with(prefix))
        })
        .unwrap_or(0)
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => output.transform = transform.into(),
            wl_output::Event::Name { name } => output.name = name,
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<session_v1::ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &session_v1::ExtImageCopyCaptureSessionV1,
        event: session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            session_v1::Event::BufferSize { width, height } => {
                state.pending.size = Some((width, height));
            }
            session_v1::Event::DmabufFormat { format, modifiers } if format == XRGB8888 => {
                state.pending.modifiers = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|bytes| u64::from_ne_bytes(*bytes))
                    .collect();
            }
            session_v1::Event::Done => {
                state.constraints = Some(std::mem::take(&mut state.pending));
                state.constraints_changed = true;
            }
            session_v1::Event::Stopped => state.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<frame_v1::ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &frame_v1::ExtImageCopyCaptureFrameV1,
        event: frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame_v1::Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                state.presented = Some(seconds * 1_000_000_000 + u64::from(tv_nsec));
            }
            frame_v1::Event::Ready => {
                state.frame = Some(FrameResult::Ready(state.presented.take()));
            }
            frame_v1::Event::Failed { reason } => {
                state.presented = None;
                state.frame = Some(FrameResult::Failed(reason));
            }
            _ => {}
        }
    }
}

macro_rules! ignore_events {
    ($($interface:ty),* $(,)?) => {$(
        impl Dispatch<$interface, ()> for State {
            fn event(
                _: &mut Self,
                _: &$interface,
                _: <$interface as wayland_client::Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    )*};
}

ignore_events!(
    wl_buffer::WlBuffer,
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1,
);

#[cfg(test)]
mod tests {
    use super::*;

    /// `matrix` (row-major) applied to (r, g, b, 1).
    fn apply(matrix: &[f32; 16], rgb: [f32; 3]) -> [f32; 4] {
        let v = [rgb[0], rgb[1], rgb[2], 1.0];
        std::array::from_fn(|row| (0..4).map(|col| matrix[row * 4 + col] * v[col]).sum())
    }

    #[test]
    fn red_has_low_cb_and_high_cr() {
        // What chroma_order expects to read back: Cb about 102, Cr about 240.
        let [cb, cr, ..] = apply(&CHROMA, [1.0, 0.0, 0.0]);
        assert!((cb * 255.0 - 102.0).abs() < 2.0, "{cb}");
        assert!((cr * 255.0 - 240.0).abs() < 2.0, "{cr}");
        let [first, second, ..] = apply(&CHROMA_SWAPPED, [1.0, 0.0, 0.0]);
        assert_eq!((first, second), (cr, cb));
    }

    #[test]
    fn grey_has_neutral_chroma() {
        let [cb, cr, ..] = apply(&CHROMA, [0.5, 0.5, 0.5]);
        assert!((cb - 128.0 / 255.0).abs() < 1e-3 && (cr - 128.0 / 255.0).abs() < 1e-3);
    }
}
