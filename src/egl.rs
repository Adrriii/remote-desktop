//! Lets the graphics card copy a shown picture into ordinary memory. Its driver's libraries are looked
//! for when they are needed, as a computer without them can still do without.
use crate::kms::Planes;
use anyhow::{Context, Result, ensure};
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, OwnedFd};

type Ptr = *mut c_void;

unsafe extern "C" {
    fn dlopen(name: *const c_char, how: c_int) -> Ptr;
    fn dlsym(lib: Ptr, name: *const c_char) -> Ptr;
}

fn library(names: &[&str]) -> Result<Ptr> {
    names.iter().map(|n| unsafe { dlopen(CString::new(*n).unwrap().as_ptr(), 2) }).find(|p| !p.is_null()).with_context(|| format!("{} is missing", names[0]))
}

macro_rules! functions {
    ($name:ident { $($f:ident: fn($($a:ty),*) $(-> $r:ty)?;)* }) => {
        #[allow(non_snake_case)]
        struct $name { $($f: unsafe extern "C" fn($($a),*) $(-> $r)?,)* }
        impl $name {
            fn load(get: impl Fn(&CStr) -> Ptr) -> Result<Self> {
                Ok($name { $($f: {
                    let p = get(&CString::new(stringify!($f)).unwrap());
                    ensure!(!p.is_null(), "{} is missing", stringify!($f));
                    unsafe { std::mem::transmute::<Ptr, unsafe extern "C" fn($($a),*) $(-> $r)?>(p) }
                },)* })
            }
        }
    };
}

functions!(Egl {
    eglGetPlatformDisplay: fn(c_uint, Ptr, *const isize) -> Ptr;
    eglInitialize: fn(Ptr, *mut c_int, *mut c_int) -> c_uint;
    eglBindAPI: fn(c_uint) -> c_uint;
    eglChooseConfig: fn(Ptr, *const c_int, *mut Ptr, c_int, *mut c_int) -> c_uint;
    eglCreateContext: fn(Ptr, Ptr, Ptr, *const c_int) -> Ptr;
    eglMakeCurrent: fn(Ptr, Ptr, Ptr, Ptr) -> c_uint;
    eglDestroyContext: fn(Ptr, Ptr) -> c_uint;
    eglTerminate: fn(Ptr) -> c_uint;
    eglCreateImageKHR: fn(Ptr, Ptr, c_uint, Ptr, *const c_int) -> Ptr;
    eglDestroyImageKHR: fn(Ptr, Ptr) -> c_uint;
    eglGetError: fn() -> c_int;
});

functions!(Gles {
    glGenTextures: fn(c_int, *mut c_uint);
    glBindTexture: fn(c_uint, c_uint);
    glTexParameteri: fn(c_uint, c_uint, c_int);
    glTexImage2D: fn(c_uint, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint, *const c_void);
    glEGLImageTargetTexture2DOES: fn(c_uint, Ptr);
    glGenFramebuffers: fn(c_int, *mut c_uint);
    glBindFramebuffer: fn(c_uint, c_uint);
    glFramebufferTexture2D: fn(c_uint, c_uint, c_uint, c_uint, c_int);
    glCheckFramebufferStatus: fn(c_uint) -> c_uint;
    glCreateShader: fn(c_uint) -> c_uint;
    glShaderSource: fn(c_uint, c_int, *const *const c_char, *const c_int);
    glCompileShader: fn(c_uint);
    glCreateProgram: fn() -> c_uint;
    glAttachShader: fn(c_uint, c_uint);
    glLinkProgram: fn(c_uint);
    glGetProgramiv: fn(c_uint, c_uint, *mut c_int);
    glUseProgram: fn(c_uint);
    glGetUniformLocation: fn(c_uint, *const c_char) -> c_int;
    glUniform4f: fn(c_int, f32, f32, f32, f32);
    glGetAttribLocation: fn(c_uint, *const c_char) -> c_int;
    glVertexAttribPointer: fn(c_uint, c_int, c_uint, u8, c_int, *const c_void);
    glEnableVertexAttribArray: fn(c_uint);
    glViewport: fn(c_int, c_int, c_int, c_int);
    glDrawArrays: fn(c_uint, c_int, c_int);
    glPixelStorei: fn(c_uint, c_int);
    glReadPixels: fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void);
    glFinish: fn();
    glGetError: fn() -> c_uint;
    glGetString: fn(c_uint) -> *const c_char;
});

const TEXTURE_2D: c_uint = 0x0DE1;
const EXTERNAL: c_uint = 0x8D65;
const FRAMEBUFFER: c_uint = 0x8D40;
const RGBA: c_uint = 0x1908;
const BYTE: c_uint = 0x1401;
const FLOAT: c_uint = 0x1406;

const VERTEX: &str = "attribute vec2 p; uniform vec4 part; varying vec2 at; void main() { at = part.xy + (p * 0.5 + 0.5) * part.zw; gl_Position = vec4(p, 0.0, 1.0); }";
/// Swapped, so that it arrives in memory as the rest of the program wants it.
const FRAGMENT: &str = "#extension GL_OES_EGL_image_external : require\nprecision highp float; uniform samplerExternalOES t; varying vec2 at; void main() { gl_FragColor = texture2D(t, at).bgra; }";

pub struct Gl {
    egl: Egl,
    gl: Gles,
    display: Ptr,
    context: Ptr,
    texture: c_uint,
    target: c_uint,
    part: c_int,
    size: (usize, usize),
    // Until the display is closed.
    device: Ptr,
    gbm: Gbm,
    _card: OwnedFd,
}

functions!(Gbm {
    gbm_create_device: fn(c_int) -> Ptr;
    gbm_device_destroy: fn(Ptr);
});

impl Gl {
    /// For the graphics card with this name in /dev/dri.
    pub fn new(card: &str) -> Result<Self> {
        unsafe {
            let from = |lib: Ptr| move |n: &CStr| dlsym(lib, n.as_ptr());
            let lib = library(&["libEGL.so.1"])?;
            let get: unsafe extern "C" fn(*const c_char) -> Ptr = std::mem::transmute({
                let p = dlsym(lib, c"eglGetProcAddress".as_ptr());
                ensure!(!p.is_null(), "libEGL is too old");
                p
            });
            let find = |lib: Ptr| move |n: &CStr| {
                let p = dlsym(lib, n.as_ptr());
                if p.is_null() { get(n.as_ptr()) } else { p }
            };
            let egl = Egl::load(find(lib))?;
            let gl = Gles::load(find(library(&["libGLESv2.so.2"])?))?;
            let gbm = Gbm::load(from(library(&["libgbm.so.1"])?))?;
            // The part of the card meant for drawing, which nobody has to be in charge of.
            let node = std::fs::read_dir(format!("/sys/class/drm/{card}/device/drm")).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| n.starts_with("renderD")).context("This graphics card only shows pictures.")?;
            let fd: OwnedFd = std::fs::File::options().read(true).write(true).open(format!("/dev/dri/{node}"))?.into();
            let device = (gbm.gbm_create_device)(fd.as_raw_fd());
            ensure!(!device.is_null(), "no graphics device");
            let display = (egl.eglGetPlatformDisplay)(0x31D7, device, std::ptr::null());
            ensure!(!display.is_null() && (egl.eglInitialize)(display, std::ptr::null_mut(), std::ptr::null_mut()) != 0, "The graphics driver does not start ({:x}).", (egl.eglGetError)());
            ensure!((egl.eglBindAPI)(0x30A0) != 0, "no OpenGL ES");
            let (mut config, mut n) = (std::ptr::null_mut(), 0);
            // Any surface, as none is used; OpenGL ES 2.
            (egl.eglChooseConfig)(display, [0x3033, 0, 0x3040, 4, 0x3038].as_ptr(), &mut config, 1, &mut n);
            let context = (egl.eglCreateContext)(display, if n > 0 { config } else { std::ptr::null_mut() }, std::ptr::null_mut(), [0x3098, 2, 0x3038].as_ptr());
            ensure!(!context.is_null(), "The graphics driver refuses ({:x}).", (egl.eglGetError)());
            ensure!((egl.eglMakeCurrent)(display, std::ptr::null_mut(), std::ptr::null_mut(), context) != 0, "The graphics driver refuses ({:x}).", (egl.eglGetError)());

            let program = (gl.glCreateProgram)();
            for (kind, text) in [(0x8B31, VERTEX), (0x8B30, FRAGMENT)] {
                let (s, text) = ((gl.glCreateShader)(kind), CString::new(text)?);
                (gl.glShaderSource)(s, 1, &text.as_ptr(), std::ptr::null());
                (gl.glCompileShader)(s);
                (gl.glAttachShader)(program, s);
            }
            (gl.glLinkProgram)(program);
            let mut ok = 0;
            (gl.glGetProgramiv)(program, 0x8B82, &mut ok);
            ensure!(ok != 0, "The graphics driver cannot copy pictures.");
            (gl.glUseProgram)(program);
            static CORNERS: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
            let p = (gl.glGetAttribLocation)(program, c"p".as_ptr()) as c_uint;
            (gl.glVertexAttribPointer)(p, 2, FLOAT, 0, 0, CORNERS.as_ptr().cast());
            (gl.glEnableVertexAttribArray)(p);
            let part = (gl.glGetUniformLocation)(program, c"part".as_ptr());
            let (mut t, mut f) = ([0; 2], 0);
            (gl.glGenTextures)(2, t.as_mut_ptr());
            (gl.glGenFramebuffers)(1, &mut f);
            (gl.glBindFramebuffer)(FRAMEBUFFER, f);
            (gl.glPixelStorei)(0x0D05, 4);
            let g = Gl { egl, gl, display, context, texture: t[0], target: t[1], part, size: (0, 0), device, gbm, _card: fd };
            // Without a card that draws, the processor does it, which is no faster than reading the
            // memory right away. It also crashes over the buffers of some virtual machines.
            let name = (g.gl.glGetString)(0x1F01);
            let name = if name.is_null() { String::new() } else { CStr::from_ptr(name).to_string_lossy().to_lowercase() };
            ensure!(!["llvmpipe", "softpipe", "swrast", "software"].iter().any(|s| name.contains(s)), "This graphics card does not draw by itself.");
            Ok(g)
        }
    }

    pub fn read(&mut self, p: &Planes, at: (usize, usize), size: (usize, usize), out: &mut [u32]) -> Result<()> {
        ensure!(out.len() == size.0 * size.1 && !p.parts.is_empty(), "wrong size");
        let (w, h) = (size.0 as c_int, size.1 as c_int);
        // Width, height and format, then each part: where it is, and how its lines lie.
        let mut a = vec![0x3057, p.size.0 as c_int, 0x3056, p.size.1 as c_int, 0x3271, p.format as u32 as c_int];
        const PART: [[c_int; 5]; 4] = [[0x3272, 0x3273, 0x3274, 0x3443, 0x3444], [0x3275, 0x3276, 0x3277, 0x3445, 0x3446], [0x3278, 0x3279, 0x327A, 0x3447, 0x3448], [0x3440, 0x3441, 0x3442, 0x3449, 0x344A]];
        for (f, k) in p.parts.iter().zip(PART) {
            a.extend([k[0], f.fd.as_raw_fd(), k[1], f.offset as c_int, k[2], f.pitch as c_int]);
            if let Some(m) = p.modifier {
                a.extend([k[3], m as u32 as c_int, k[4], (m >> 32) as c_int]);
            }
        }
        a.push(0x3038);
        let (egl, gl) = (&self.egl, &self.gl);
        unsafe {
            // Another thread's turn may have been in between.
            (egl.eglMakeCurrent)(self.display, std::ptr::null_mut(), std::ptr::null_mut(), self.context);
            let image = (egl.eglCreateImageKHR)(self.display, std::ptr::null_mut(), 0x3270, std::ptr::null_mut(), a.as_ptr());
            ensure!(!image.is_null(), "The graphics driver does not take this format ({} {:x?}, {:x}).", p.format, p.modifier, (egl.eglGetError)());
            while (gl.glGetError)() != 0 {}
            if self.size != size {
                (gl.glBindTexture)(TEXTURE_2D, self.target);
                (gl.glTexImage2D)(TEXTURE_2D, 0, RGBA as c_int, w, h, 0, RGBA, BYTE, std::ptr::null());
                (gl.glFramebufferTexture2D)(FRAMEBUFFER, 0x8CE0, TEXTURE_2D, self.target, 0);
                self.size = size;
            }
            (gl.glBindTexture)(EXTERNAL, self.texture);
            // Pixel by pixel, nothing in between.
            (gl.glTexParameteri)(EXTERNAL, 0x2801, 0x2600);
            (gl.glTexParameteri)(EXTERNAL, 0x2800, 0x2600);
            (gl.glEGLImageTargetTexture2DOES)(EXTERNAL, image);
            let (fw, fh) = (p.size.0 as f32, p.size.1 as f32);
            (gl.glUniform4f)(self.part, at.0 as f32 / fw, at.1 as f32 / fh, size.0 as f32 / fw, size.1 as f32 / fh);
            let ready = (gl.glCheckFramebufferStatus)(FRAMEBUFFER) == 0x8CD5;
            (gl.glViewport)(0, 0, w, h);
            (gl.glDrawArrays)(5, 0, 4);
            (gl.glReadPixels)(0, 0, w, h, RGBA, BYTE, out.as_mut_ptr().cast());
            let e = (gl.glGetError)();
            (egl.eglDestroyImageKHR)(self.display, image);
            ensure!(ready && e == 0, "The graphics driver could not copy the picture ({e:x}).");
        }
        Ok(())
    }
}

impl Drop for Gl {
    fn drop(&mut self) {
        unsafe {
            (self.gl.glFinish)();
            (self.egl.eglMakeCurrent)(self.display, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
            (self.egl.eglDestroyContext)(self.display, self.context);
            (self.egl.eglTerminate)(self.display);
            (self.gbm.gbm_device_destroy)(self.device);
        }
    }
}
