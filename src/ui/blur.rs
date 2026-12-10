use std::sync::{Arc, Mutex};

use eframe::egui::{PaintCallback, Rect, Ui};
use eframe::glow::{self, HasContext};

const MAX_KERNEL_RADIUS: usize = 32;

#[derive(Default)]
struct BlurState {
    resources: Option<Resources>,
    failed: bool,
}

#[derive(Clone, Default)]
pub struct BackdropBlur {
    state: Arc<Mutex<BlurState>>,
}

struct Resources {
    program: glow::Program,
    vertex_array: glow::VertexArray,
    vertex_buffer: glow::Buffer,
    framebuffers: [glow::Framebuffer; 2],
    textures: [glow::Texture; 3],
    direction: glow::UniformLocation,
    weights: glow::UniformLocation,
    kernel_size: glow::UniformLocation,
    width: i32,
    height: i32,
    half_width: i32,
    half_height: i32,
}

impl BackdropBlur {
    pub fn paint(&self, ui: &mut Ui, rect: Rect, radius: f32) {
        let state = Arc::clone(&self.state);
        ui.painter().add(PaintCallback {
            rect,
            callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |info, painter| {
                if info.screen_size_px.contains(&0) {
                    return;
                }
                let mut state = state.lock().unwrap();
                if state.failed {
                    return;
                }
                let gl = painter.gl();
                let size = [info.screen_size_px[0] as i32, info.screen_size_px[1] as i32];
                if state
                    .resources
                    .as_ref()
                    .is_some_and(|resources| [resources.width, resources.height] != size)
                {
                    if let Some(resources) = state.resources.take() {
                        unsafe { resources.destroy(gl) };
                    }
                }
                if state.resources.is_none() {
                    match unsafe { Resources::new(gl, size) } {
                        Ok(resources) => state.resources = Some(resources),
                        Err(error) => {
                            eprintln!("Не удалось включить размытие подложки: {error}");
                            state.failed = true;
                            return;
                        }
                    }
                }
                let resources = state.resources.as_ref().unwrap();
                let radius = radius * info.pixels_per_point;
                let clip = info.clip_rect.intersect(rect);
                let left = (clip.left() * info.pixels_per_point).floor() as i32;
                let top = (clip.top() * info.pixels_per_point).floor() as i32;
                let right = (clip.right() * info.pixels_per_point).ceil() as i32;
                let bottom = (clip.bottom() * info.pixels_per_point).ceil() as i32;
                let height = info.screen_size_px[1] as i32;
                let scissor = [
                    left.max(0),
                    (height - bottom).max(0),
                    (right - left).max(0),
                    (bottom - top).max(0),
                ];
                if scissor[2] == 0 || scissor[3] == 0 {
                    return;
                }
                unsafe { resources.render(gl, painter.intermediate_fbo(), radius, scissor) };
            })),
        });
    }

    pub fn destroy(&self, gl: &glow::Context) {
        let mut state = self.state.lock().unwrap();
        if let Some(resources) = state.resources.take() {
            unsafe { resources.destroy(gl) };
        }
    }
}

impl Resources {
    unsafe fn new(gl: &glow::Context, [width, height]: [i32; 2]) -> Result<Self, String> {
        unsafe {
            let vertex = compile_shader(gl, glow::VERTEX_SHADER, VERTEX_SHADER)?;
            let fragment = compile_shader(gl, glow::FRAGMENT_SHADER, FRAGMENT_SHADER)?;
            let program = gl.create_program()?;
            gl.attach_shader(program, vertex);
            gl.attach_shader(program, fragment);
            gl.bind_attrib_location(program, 0, "a_position");
            gl.link_program(program);
            gl.detach_shader(program, vertex);
            gl.detach_shader(program, fragment);
            gl.delete_shader(vertex);
            gl.delete_shader(fragment);
            if !gl.get_program_link_status(program) {
                let error = gl.get_program_info_log(program);
                gl.delete_program(program);
                return Err(error);
            }
            let direction = gl
                .get_uniform_location(program, "u_direction")
                .ok_or_else(|| "uniform u_direction не найден".to_owned())?;
            let weights = gl
                .get_uniform_location(program, "u_weights")
                .ok_or_else(|| "uniform u_weights не найден".to_owned())?;
            let kernel_size = gl
                .get_uniform_location(program, "u_kernel_size")
                .ok_or_else(|| "uniform u_kernel_size не найден".to_owned())?;
            let source = gl
                .get_uniform_location(program, "u_source")
                .ok_or_else(|| "uniform u_source не найден".to_owned())?;
            gl.use_program(Some(program));
            gl.uniform_1_i32(Some(&source), 0);
            let vertex_array = gl.create_vertex_array()?;
            let vertex_buffer = gl.create_buffer()?;
            gl.bind_vertex_array(Some(vertex_array));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vertex_buffer));
            let vertices: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
            let bytes = std::slice::from_raw_parts(vertices.as_ptr().cast::<u8>(), 32);
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STATIC_DRAW);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
            let half_width = ((width + 1) / 2).max(1);
            let half_height = ((height + 1) / 2).max(1);
            let textures = [
                gl.create_texture()?,
                gl.create_texture()?,
                gl.create_texture()?,
            ];
            let framebuffers = [gl.create_framebuffer()?, gl.create_framebuffer()?];
            gl.active_texture(glow::TEXTURE0);
            for (index, texture) in textures.into_iter().enumerate() {
                let (texture_width, texture_height) = if index == 0 {
                    (width, height)
                } else {
                    (half_width, half_height)
                };
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    texture_width,
                    texture_height,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                if index > 0 {
                    let framebuffer = framebuffers[index - 1];
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                    gl.framebuffer_texture_2d(
                        glow::FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT0,
                        glow::TEXTURE_2D,
                        Some(texture),
                        0,
                    );
                    if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE
                    {
                        return Err("неполный framebuffer для размытия".into());
                    }
                }
            }
            Ok(Self {
                program,
                vertex_array,
                vertex_buffer,
                framebuffers,
                textures,
                direction,
                weights,
                kernel_size,
                width,
                height,
                half_width,
                half_height,
            })
        }
    }

    unsafe fn render(
        &self,
        gl: &glow::Context,
        target: Option<glow::Framebuffer>,
        radius: f32,
        scissor: [i32; 4],
    ) {
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, target);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::BLEND);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.textures[0]));
            gl.copy_tex_sub_image_2d(glow::TEXTURE_2D, 0, 0, 0, 0, 0, self.width, self.height);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vertex_array));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vertex_buffer));
            let half_size = [self.half_width, self.half_height];
            self.pass(
                gl,
                Some(self.framebuffers[0]),
                self.textures[0],
                half_size,
                [0.0, 0.0],
                1,
            );
            let (weights, kernel_size) = gaussian_kernel(radius);
            gl.uniform_1_f32_slice(Some(&self.weights), &weights);
            self.pass(
                gl,
                Some(self.framebuffers[1]),
                self.textures[1],
                half_size,
                [1.0 / self.half_width as f32, 0.0],
                kernel_size,
            );
            self.pass(
                gl,
                Some(self.framebuffers[0]),
                self.textures[2],
                half_size,
                [0.0, 1.0 / self.half_height as f32],
                kernel_size,
            );
            gl.enable(glow::SCISSOR_TEST);
            gl.scissor(scissor[0], scissor[1], scissor[2], scissor[3]);
            self.pass(
                gl,
                target,
                self.textures[1],
                [self.width, self.height],
                [0.0, 0.0],
                1,
            );
            gl.disable(glow::SCISSOR_TEST);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.use_program(None);
        }
    }

    unsafe fn pass(
        &self,
        gl: &glow::Context,
        framebuffer: Option<glow::Framebuffer>,
        texture: glow::Texture,
        viewport: [i32; 2],
        direction: [f32; 2],
        kernel_size: i32,
    ) {
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, framebuffer);
            gl.viewport(0, 0, viewport[0], viewport[1]);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.uniform_2_f32(Some(&self.direction), direction[0], direction[1]);
            gl.uniform_1_i32(Some(&self.kernel_size), kernel_size);
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        unsafe {
            for framebuffer in self.framebuffers {
                gl.delete_framebuffer(framebuffer);
            }
            for texture in self.textures {
                gl.delete_texture(texture);
            }
            gl.delete_buffer(self.vertex_buffer);
            gl.delete_vertex_array(self.vertex_array);
            gl.delete_program(self.program);
        }
    }
}

fn gaussian_kernel(radius: f32) -> ([f32; MAX_KERNEL_RADIUS + 1], i32) {
    let sigma = (radius.max(0.0) * 0.25).max(0.75);
    let kernel_radius = ((sigma * 3.0).ceil() as usize).clamp(1, MAX_KERNEL_RADIUS);
    let mut weights = [0.0; MAX_KERNEL_RADIUS + 1];
    weights[0] = 1.0;
    let mut sum = 1.0;
    for (index, weight) in weights
        .iter_mut()
        .enumerate()
        .take(kernel_radius + 1)
        .skip(1)
    {
        *weight = (-0.5 * (index as f32 / sigma).powi(2)).exp();
        sum += 2.0 * *weight;
    }
    for weight in weights.iter_mut().take(kernel_radius + 1) {
        *weight /= sum;
    }
    (weights, kernel_radius as i32 + 1)
}

unsafe fn compile_shader(
    gl: &glow::Context,
    kind: u32,
    source: &str,
) -> Result<glow::Shader, String> {
    unsafe {
        let shader = gl.create_shader(kind)?;
        gl.shader_source(shader, source);
        gl.compile_shader(shader);
        if gl.get_shader_compile_status(shader) {
            Ok(shader)
        } else {
            let error = gl.get_shader_info_log(shader);
            gl.delete_shader(shader);
            Err(error)
        }
    }
}

const VERTEX_SHADER: &str = r#"
attribute vec2 a_position;
varying vec2 v_uv;
void main() {
    v_uv = a_position * 0.5 + 0.5;
    gl_Position = vec4(a_position, 0.0, 1.0);
}
"#;

const FRAGMENT_SHADER: &str = r#"
precision highp float;
uniform sampler2D u_source;
uniform vec2 u_direction;
uniform float u_weights[33];
uniform int u_kernel_size;
varying vec2 v_uv;
void main() {
    if (u_kernel_size == 1) {
        gl_FragColor = texture2D(u_source, v_uv);
        return;
    }
    vec4 color = texture2D(u_source, v_uv) * u_weights[0];
    for (int i = 1; i <= 32; i++) {
        if (i >= u_kernel_size) {
            break;
        }
        vec2 offset = u_direction * float(i);
        color += texture2D(u_source, v_uv + offset) * u_weights[i];
        color += texture2D(u_source, v_uv - offset) * u_weights[i];
    }
    gl_FragColor = color;
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaussian_kernel_is_dense_and_normalized() {
        for radius in [14.0, 20.0, 40.0] {
            let (weights, size) = gaussian_kernel(radius);
            let size = size as usize;
            let sum: f32 = weights[0] + 2.0 * weights[1..size].iter().sum::<f32>();
            assert!((sum - 1.0).abs() < 0.0001);
            for index in 1..size {
                assert!(weights[index] > 0.0);
                assert!(weights[index] < weights[index - 1]);
            }
        }
    }
}
