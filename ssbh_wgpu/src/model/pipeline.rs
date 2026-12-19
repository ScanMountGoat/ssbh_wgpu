use futures::executor::block_on;
use ssbh_data::matl_data::{BlendFactor, BlendStateData, MatlEntryData};
use tracing::{error, warn};

use crate::{
    SharedRenderData,
    renderer::{MSAA_SAMPLE_COUNT, RGBA_COLOR_FORMAT},
    shadergen::ShaderWgsl,
};

// Create some helper structs to simplify the function signatures.
pub struct PipelineData {
    pub layout: wgpu::PipelineLayout,
}

impl PipelineData {
    pub fn new(device: &wgpu::Device) -> Self {
        let layout = crate::shader::model::create_pipeline_layout(device);
        Self { layout }
    }
}

// Uniquely identify pipelines assuming a shared WGSL source.
// Depth state is set per mesh rather than per material.
// This means we can't always have one pipeline per material.
// In practice, there will usually be one pipeline per material.
#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub(crate) struct PipelineKey {
    enable_depth_write: bool,
    enable_depth_test: bool,
    blend: Option<wgpu::BlendState>,
    cull_mode: Option<wgpu::Face>,
    polygon_mode: wgpu::PolygonMode,
    alpha_to_coverage_enabled: bool,
    surface_format: wgpu::TextureFormat,
    // TODO: This shouldn't include the renderpass like _opaque.
    pub(crate) shader_label: String,
}

impl PipelineKey {
    pub fn new(
        disable_depth_write: bool,
        disable_depth_test: bool,
        material: Option<&MatlEntryData>,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        // Pipeline state takes most of its settings from the material.
        // The mesh object is just used for depth settings.
        // If matl parameters are not present, use fallback values.
        let rasterizer_state_data =
            material.and_then(|m| m.rasterizer_states.first().map(|p| &p.data));
        let blend_state_data = material.and_then(|m| m.blend_states.first().map(|p| &p.data));

        let shader_label = material.map(|m| m.shader_label.clone()).unwrap_or_default();

        Self {
            enable_depth_write: !disable_depth_write,
            enable_depth_test: !disable_depth_test,
            cull_mode: rasterizer_state_data.and_then(|r| match r.cull_mode {
                ssbh_data::matl_data::CullMode::Back => Some(wgpu::Face::Back),
                ssbh_data::matl_data::CullMode::Front => Some(wgpu::Face::Front),
                ssbh_data::matl_data::CullMode::Disabled => None,
            }),
            polygon_mode: wgpu::PolygonMode::Fill, // TODO: set by rasterizer state
            blend: blend_state_data.map(blend_state),
            alpha_to_coverage_enabled: blend_state_data
                .map(|b| b.alpha_sample_to_coverage)
                .unwrap_or(false),
            surface_format,
            shader_label,
        }
    }

    pub fn with_material(&self, material: Option<&MatlEntryData>) -> Self {
        Self::new(
            !self.enable_depth_write,
            !self.enable_depth_test,
            material,
            self.surface_format,
        )
    }
}

pub fn pipeline(
    device: &wgpu::Device,
    shared_data: &SharedRenderData,
    key: &PipelineKey,
) -> wgpu::RenderPipeline {
    let depth_stencil = Some(depth_stencil_state(
        key.enable_depth_write,
        key.enable_depth_test,
    ));
    // TODO: RasterizerState settings.
    let primitive = wgpu::PrimitiveState {
        topology: wgpu::PrimitiveTopology::TriangleList,
        strip_index_format: None,
        front_face: wgpu::FrontFace::Ccw,
        cull_mode: key.cull_mode,
        // Setting this to anything other than Fill requires Features::NON_FILL_POLYGON_MODE
        polygon_mode: wgpu::PolygonMode::Fill, // TODO: set by rasterizer state
        conservative: false,
        unclipped_depth: false,
    };
    let multisample = wgpu::MultisampleState {
        // MSAA is required for alpha to coverage to work on metal.
        count: MSAA_SAMPLE_COUNT,
        alpha_to_coverage_enabled: key.alpha_to_coverage_enabled,
        ..Default::default()
    };
    let color_targets = [Some(wgpu::ColorTargetState {
        format: key.surface_format,
        blend: key.blend,
        write_mask: wgpu::ColorWrites::ALL,
    })];

    if let Some(program) = shared_data.database.get(&key.shader_label) {
        let module = compile_generated_module(device, &key.shader_label, &program);

        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&key.shader_label),
            layout: Some(&shared_data.pipeline_data.layout),
            vertex: crate::shader::model::vertex_state(
                &module,
                &crate::shader::model::vs_generated_entry(
                    wgpu::VertexStepMode::Vertex,
                    wgpu::VertexStepMode::Vertex,
                ),
            ),
            fragment: Some(crate::shader::model::fragment_state(
                &module,
                &crate::shader::model::fs_generated_entry(color_targets),
            )),
            primitive,
            depth_stencil,
            multisample,
            multiview_mask: None,
            cache: None,
        })
    } else {
        // Use the original ubershader entry as a fallback if no program is found.
        // This shader should always compile.
        warn!(
            "Unable to generate code for {:?} due to no shader database entry",
            key.shader_label
        );
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(&key.shader_label),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(
                crate::shader::model::SOURCE,
            )),
        });

        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&key.shader_label),
            layout: Some(&shared_data.pipeline_data.layout),
            vertex: crate::shader::model::vertex_state(
                &module,
                &crate::shader::model::vs_main_entry(
                    wgpu::VertexStepMode::Vertex,
                    wgpu::VertexStepMode::Vertex,
                ),
            ),
            fragment: Some(crate::shader::model::fragment_state(
                &module,
                &crate::shader::model::fs_main_entry(color_targets),
            )),
            primitive,
            depth_stencil,
            multisample,
            multiview_mask: None,
            cache: None,
        })
    }
}

fn compile_generated_module(
    device: &wgpu::Device,
    label: &str,
    program: &smush_shader::ShaderProgram,
) -> wgpu::ShaderModule {
    let shader_wgsl = ShaderWgsl::new(program);
    let source = shader_wgsl.create_model_shader();

    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let mut module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Owned(source)),
    });
    if let Some(error) = block_on(scope.pop()) {
        // The error scope converts a panic into an error.
        // The default value for the shader module at this point isn't valid, so set it here.
        error!("Error compiling pipeline: {error}");
        // Use the generated entry to make the errors easier to spot in the viewport.
        module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(
                crate::shader::model::SOURCE,
            )),
        });
    }

    module
}

pub fn depth_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    let module = crate::shader::model::create_shader_module(device);
    let render_pipeline_layout = crate::shader::model::create_pipeline_layout(device);

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Render Pipeline Depth"),
        layout: Some(&render_pipeline_layout),
        vertex: crate::shader::model::vertex_state(
            &module,
            &crate::shader::model::vs_depth_entry(
                wgpu::VertexStepMode::Vertex,
                wgpu::VertexStepMode::Vertex,
            ),
        ),
        fragment: None,
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: Some(depth_stencil_state(true, true)),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

pub fn invalid_shader_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    model_pipeline_from_entry(
        device,
        "vs_main_invalid",
        "fs_invalid_shader",
        "Model Invalid Shader",
    )
}

pub fn selected_material_pipeline(
    device: &wgpu::Device,
    shared_data: &SharedRenderData,
    shader_label: &str,
) -> wgpu::RenderPipeline {
    material_mask_pipeline(device, shared_data, shader_label)
}

pub fn invalid_attributes_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    model_pipeline_from_entry(
        device,
        "vs_main_invalid",
        "fs_invalid_attributes",
        "Model Invalid Attributes",
    )
}

pub fn debug_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    model_pipeline_from_entry(device, "vs_main", "fs_debug", "Model Debug")
}

pub fn silhouette_pipeline(
    device: &wgpu::Device,
    surface_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let module = crate::shader::model::create_shader_module(device);
    let render_pipeline_layout = crate::shader::model::create_pipeline_layout(device);

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Model Silhouette"),
        layout: Some(&render_pipeline_layout),
        vertex: crate::shader::model::vertex_state(
            &module,
            &crate::shader::model::vs_main_entry(
                wgpu::VertexStepMode::Vertex,
                wgpu::VertexStepMode::Vertex,
            ),
        ),
        fragment: Some(crate::shader::model::fragment_state(
            &module,
            &crate::shader::model::fs_solid_entry([Some(surface_format.into())]),
        )),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

pub fn wireframe_pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    let module = crate::shader::model::create_shader_module(device);
    let render_pipeline_layout = crate::shader::model::create_pipeline_layout(device);

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Model Wireframe"),
        layout: Some(&render_pipeline_layout),
        vertex: crate::shader::model::vertex_state(
            &module,
            &crate::shader::model::vs_main_entry(
                wgpu::VertexStepMode::Vertex,
                wgpu::VertexStepMode::Vertex,
            ),
        ),
        fragment: Some(crate::shader::model::fragment_state(
            &module,
            &crate::shader::model::fs_solid_entry([Some(RGBA_COLOR_FORMAT.into())]),
        )),
        primitive: wgpu::PrimitiveState {
            polygon_mode: wgpu::PolygonMode::Line,
            ..Default::default()
        },
        depth_stencil: Some(depth_stencil_state(true, true)),
        multisample: wgpu::MultisampleState {
            count: MSAA_SAMPLE_COUNT,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}

pub fn model_pipeline_from_entry(
    device: &wgpu::Device,
    vertex_entry: &str,
    entry_point: &str,
    label: &str,
) -> wgpu::RenderPipeline {
    let module = crate::shader::model::create_shader_module(device);
    let render_pipeline_layout = crate::shader::model::create_pipeline_layout(device);

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&render_pipeline_layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some(vertex_entry),
            buffers: &[
                Some(crate::shader::model::VertexInput0::vertex_buffer_layout(
                    wgpu::VertexStepMode::Vertex,
                )),
                Some(crate::shader::model::VertexInput1::vertex_buffer_layout(
                    wgpu::VertexStepMode::Vertex,
                )),
            ],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some(entry_point),
            targets: &[Some(RGBA_COLOR_FORMAT.into())],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState {
            // Force culling to prevent z-fighting on some double sided mehes.
            cull_mode: Some(wgpu::Face::Back),
            ..Default::default()
        },
        depth_stencil: Some(depth_stencil_state(true, true)),
        multisample: wgpu::MultisampleState {
            count: MSAA_SAMPLE_COUNT,
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}

pub fn material_mask_pipeline(
    device: &wgpu::Device,
    shared_data: &SharedRenderData,
    shader_label: &str,
) -> wgpu::RenderPipeline {
    if let Some(program) = shared_data.database.get(shader_label) {
        let module = compile_generated_module(device, shader_label, &program);

        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Model Selected Material"),
            layout: Some(&shared_data.pipeline_data.layout),
            vertex: crate::shader::model::vertex_state(
                &module,
                &crate::shader::model::vs_generated_entry(
                    wgpu::VertexStepMode::Vertex,
                    wgpu::VertexStepMode::Vertex,
                ),
            ),
            fragment: Some(crate::shader::model::fragment_state(
                &module,
                &crate::shader::model::fs_selected_material_generated_entry([Some(
                    RGBA_COLOR_FORMAT.into(),
                )]),
            )),
            primitive: wgpu::PrimitiveState {
                // TODO: Should this use the actual model's culling setting?
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: crate::renderer::DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                // Use a small negative bias to fix z-fighting.
                bias: wgpu::DepthBiasState {
                    constant: -2,
                    slope_scale: -1.0,
                    clamp: 0.0,
                },
            }),
            multisample: wgpu::MultisampleState {
                count: MSAA_SAMPLE_COUNT,
                ..Default::default()
            },
            multiview_mask: None,
            cache: None,
        })
    } else {
        let module = crate::shader::model::create_shader_module(device);
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Model Selected Material"),
            layout: Some(&shared_data.pipeline_data.layout),
            vertex: crate::shader::model::vertex_state(
                &module,
                &crate::shader::model::vs_main_entry(
                    wgpu::VertexStepMode::Vertex,
                    wgpu::VertexStepMode::Vertex,
                ),
            ),
            fragment: Some(crate::shader::model::fragment_state(
                &module,
                &crate::shader::model::fs_selected_material_entry([Some(RGBA_COLOR_FORMAT.into())]),
            )),
            primitive: wgpu::PrimitiveState {
                // TODO: Should this use the actual model's culling setting?
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: crate::renderer::DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                // Use a small negative bias to fix z-fighting.
                bias: wgpu::DepthBiasState {
                    constant: -2,
                    slope_scale: -1.0,
                    clamp: 0.0,
                },
            }),
            multisample: wgpu::MultisampleState {
                count: MSAA_SAMPLE_COUNT,
                ..Default::default()
            },
            multiview_mask: None,
            cache: None,
        })
    }
}

// TODO: Move this to lib.rs?
pub fn depth_stencil_state(depth_write: bool, depth_test: bool) -> wgpu::DepthStencilState {
    wgpu::DepthStencilState {
        format: crate::renderer::DEPTH_FORMAT,
        depth_write_enabled: Some(depth_write),
        depth_compare: if depth_test {
            Some(wgpu::CompareFunction::LessEqual)
        } else {
            Some(wgpu::CompareFunction::Always)
        },
        stencil: wgpu::StencilState::default(),
        bias: wgpu::DepthBiasState::default(),
    }
}

pub fn uv_pipeline(
    device: &wgpu::Device,
    surface_format: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    let module = crate::shader::model::create_shader_module(device);
    let render_pipeline_layout = crate::shader::model::create_pipeline_layout(device);

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Model UV"),
        layout: Some(&render_pipeline_layout),
        vertex: crate::shader::model::vertex_state(
            &module,
            &crate::shader::model::vs_uv_entry(
                wgpu::VertexStepMode::Vertex,
                wgpu::VertexStepMode::Vertex,
            ),
        ),
        fragment: Some(crate::shader::model::fragment_state(
            &module,
            &crate::shader::model::fs_uv_entry([Some(surface_format.into())]),
        )),
        primitive: wgpu::PrimitiveState {
            // Use wireframe rendering to show UV edges.
            polygon_mode: wgpu::PolygonMode::Line,
            ..Default::default()
        },
        depth_stencil: Some(depth_stencil_state(true, true)),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

// TODO: These can be easily unit tested.
fn blend_state(blend_state: &BlendStateData) -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: blend_factor(blend_state.source_color),
            dst_factor: blend_factor(blend_state.destination_color),
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        },
    }
}

fn blend_factor(factor: BlendFactor) -> wgpu::BlendFactor {
    match factor {
        BlendFactor::Zero => wgpu::BlendFactor::Zero,
        BlendFactor::One => wgpu::BlendFactor::One,
        BlendFactor::SourceAlpha => wgpu::BlendFactor::SrcAlpha,
        BlendFactor::DestinationAlpha => wgpu::BlendFactor::DstAlpha,
        BlendFactor::SourceColor => wgpu::BlendFactor::Src,
        BlendFactor::DestinationColor => wgpu::BlendFactor::Dst,
        BlendFactor::OneMinusSourceAlpha => wgpu::BlendFactor::OneMinusSrcAlpha,
        BlendFactor::OneMinusDestinationAlpha => wgpu::BlendFactor::OneMinusDstAlpha,
        BlendFactor::OneMinusSourceColor => wgpu::BlendFactor::OneMinusSrc,
        BlendFactor::OneMinusDestinationColor => wgpu::BlendFactor::OneMinusDst,
        BlendFactor::SourceAlphaSaturate => wgpu::BlendFactor::SrcAlphaSaturated,
        BlendFactor::Source1Alpha => wgpu::BlendFactor::Src1Alpha,
        BlendFactor::Source1Color => wgpu::BlendFactor::Src1,
        BlendFactor::OneMinusSource1Alpha => wgpu::BlendFactor::OneMinusSrc1Alpha,
        BlendFactor::OneMinusSource1Color => wgpu::BlendFactor::OneMinusSrc1,
    }
}
