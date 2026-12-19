use crate::{
    CameraTransforms, ModelFolder, QueueExt, RenderSettings, ShaderDatabase, SharedRenderData,
    SkinningSettings, TransitionMaterial,
    animation::{
        AnimationTransforms, anim_frame, animate_materials, animate_skel, animate_visibility,
        lighting::animate_lighting,
    },
    bone_rendering::*,
    render_settings::MaterialType,
    shader::model::StageUniforms,
    shape::IndexedMeshBuffers,
    swing::SwingPrc,
    swing_rendering::{SwingRenderData, draw_swing_collisions},
    vertex::CombinedMeshBuffers,
};
use glam::{Mat3, Mat4, Vec3, Vec4, Vec4Swizzles, ivec4, vec3, vec4};
use mesh_creation::{
    Material, MeshBufferAccess, RenderMeshSharedData, TransformBuffers, material_data,
};
use pipeline::{PipelineKey, pipeline};
use ssbh_data::{
    matl_data::MatlEntryData, meshex_data::EntryFlags, prelude::*, skel_data::BillboardType,
};
use std::collections::{HashMap, HashSet};
use tracing::{debug, error, info};

mod mesh_creation;
pub mod pipeline;

/// A renderable version of a [ModelFolder].
///
/// This encapsulates data shared between [RenderMesh] like materials, bones, and textures.
/// Grouping shared state reduces redundant state changes for faster creation and updating.
/// Most methods affecting a mesh are only available from the parent [RenderModel] for this reason.
pub struct RenderModel {
    pub meshes: Vec<RenderMesh>,
    /// Render the visible meshes in this model when `true`.
    pub is_visible: bool,
    /// Outline all the meshes in this model when `true` regardless of which meshes are selected.
    pub is_selected: bool,
    /// The minimum XYZ coordinates for all vertex positions.
    pub min_xyz: Vec3,
    /// The maximum XYZ coordinates for all vertex positions.
    pub max_xyz: Vec3,

    transforms: TransformBuffers,

    // TODO: group these into a container struct with option fields?
    material_by_label: HashMap<String, Material>,
    metamon_material_by_label: HashMap<String, Material>,
    dark_material_by_label: HashMap<String, Material>,
    light_material_by_label: HashMap<String, Material>,

    default_material_data: Material,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    material_mask_pipeline_by_shader_label: HashMap<String, wgpu::RenderPipeline>,
    textures: Vec<(String, wgpu::Texture, wgpu::TextureViewDimension)>,

    per_model_bind_group: crate::shader::model::bind_groups::BindGroup1,
    per_object_buffer: wgpu::Buffer,

    // TODO: struct for model.xmb information?
    lightset: u32,
    is_stage: bool,

    // Skeleton
    bone_render_data: BoneRenderData,
    animation_transforms: Box<AnimationTransforms>,
    bone_names: Vec<String>,

    swing_render_data: SwingRenderData,

    mesh_buffers: CombinedMeshBuffers,
}

/// A view over the data for a single mesh object in the parent [RenderModel].
///
/// Each RenderMesh corresponds to the data for a single draw call.
// TODO: All the render data should be owned by the RenderModel.
pub struct RenderMesh {
    /// The name of the mesh object.
    pub name: String,
    /// The subindex of the mesh object if names are repeated.
    pub subindex: u64,
    /// Render this mesh when `true`.
    pub is_visible: bool,
    /// Outline this mesh when `true`.
    pub is_selected: bool,

    meshex_flags: EntryFlags, // TODO: How to update these?
    material_label: String,
    per_mesh_bind_group: crate::shader::model::bind_groups::BindGroup3,
    skinning_bind_group: crate::shader::skinning::bind_groups::BindGroup0,
    skinning_transforms_bind_group: crate::shader::skinning::bind_groups::BindGroup1,
    mesh_object_info_bind_group: crate::shader::skinning::bind_groups::BindGroup2,
    per_world_buffer: wgpu::Buffer,

    // TODO: How to update this when materials/shaders change?
    // TODO: Is there a way to only include the mesh specific information here?
    // TODO: changing the pipeline key may require compiling new pipelines
    pipeline_key: PipelineKey,
    metamon_pipeline_key: Option<PipelineKey>,
    dark_pipeline_key: Option<PipelineKey>,
    light_pipeline_key: Option<PipelineKey>,

    parent_bone_index: Option<usize>,
    vertex_count: usize,
    vertex_index_count: usize,
    access: MeshBufferAccess,
    attribute_names: Vec<String>,
}

struct BoneRenderData {
    joint_world_transforms: wgpu::Buffer,
    bone_data: crate::shader::skeleton::bind_groups::BindGroup1,
    joint_data: crate::shader::skeleton::bind_groups::BindGroup1,
    // TODO: Use instancing instead?
    bone_bind_groups: Vec<crate::shader::skeleton::bind_groups::BindGroup2>,
}

impl RenderModel {
    pub fn from_folder(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        model: &ModelFolder,
        shared_data: &SharedRenderData,
        render_settings: &RenderSettings,
    ) -> Self {
        info!("Creating render model.");
        // TODO: Should this use the file names in the modl itself?
        // TODO: Avoid creating the render model if there is no mesh?
        let shared_data = RenderMeshSharedData {
            mesh: model.find_mesh(),
            meshex: model.find_meshex(),
            modl: model.find_modl(),
            skel: model.find_skel(),
            matl: model.find_matl(),
            metamon_matl: model.find_metamon_matl(),
            light_matl: model.find_light_matl(),
            dark_matl: model.find_dark_matl(),
            adj: model.find_adj(),
            hlpb: model.find_hlpb(),
            model_xmb: model.find_model_xmb(),
            nutexbs: &model.nutexbs,
            shared_data,
        };

        shared_data.to_render_model(device, queue, render_settings)
    }

    /// Finds the texture with the given `file_name`.
    pub fn get_texture(
        &self,
        file_name: &str,
    ) -> Option<(&wgpu::Texture, &wgpu::TextureViewDimension)> {
        self.textures
            .iter()
            .find(|(f, _, _)| f == file_name)
            .map(|(_, t, d)| (t, d))
    }

    /// Reassign the mesh materials based on `modl`.
    /// This does not create materials that do not already exist.
    pub fn reassign_materials(&mut self, modl: &ModlData) {
        for mesh in &mut self.meshes {
            if let Some(entry) = modl.entries.iter().find(|e| {
                e.mesh_object_name == mesh.name && e.mesh_object_subindex == mesh.subindex
            }) {
                mesh.material_label = entry.material_label.clone();
            } else {
                // TODO: Should this use Option to avoid the case where a material has an emptry string label?
                mesh.material_label = String::new();
            }
        }
    }

    /// Recreates the material render data from `materials`.
    ///
    /// This updates all material data, including texture assignments and pipeline changes like blending modes.
    /// The `material_label` for each [RenderMesh] does not change and should be updated with [RenderModel::reassign_materials].
    /// Avoid calling this every frame since creating new GPU resources is slow.
    pub fn recreate_materials(
        &mut self,
        device: &wgpu::Device,
        materials: &[MatlEntryData],
        shared_data: &SharedRenderData,
    ) {
        self.material_by_label =
            self.create_materials(device, materials, shared_data, MaterialType::Model);
    }

    /// Identical to [Self::recreate_materials] but updates the `metamon_model.numatb` materials.
    pub fn recreate_metamon_materials(
        &mut self,
        device: &wgpu::Device,
        materials: &[MatlEntryData],
        shared_data: &SharedRenderData,
    ) {
        self.metamon_material_by_label =
            self.create_materials(device, materials, shared_data, MaterialType::Ditto);
    }

    /// Identical to [Self::recreate_materials] but updates the `light_model.numatb` materials.
    pub fn recreate_light_materials(
        &mut self,
        device: &wgpu::Device,
        materials: &[MatlEntryData],
        shared_data: &SharedRenderData,
    ) {
        self.light_material_by_label =
            self.create_materials(device, materials, shared_data, MaterialType::Light);
    }

    /// Identical to [Self::recreate_materials] but updates the `dark_model.numatb` materials.
    pub fn recreate_dark_materials(
        &mut self,
        device: &wgpu::Device,
        materials: &[MatlEntryData],
        shared_data: &SharedRenderData,
    ) {
        self.dark_material_by_label =
            self.create_materials(device, materials, shared_data, MaterialType::Dark);
    }

    fn create_materials(
        &mut self,
        device: &wgpu::Device,
        materials: &[MatlEntryData],
        shared_data: &SharedRenderData,
        material_type: MaterialType,
    ) -> HashMap<String, Material> {
        materials
            .iter()
            .map(|material| {
                // Only create new pipelines as needed since creation is slow.
                // Multiple meshes often share the same pipeline configuration.
                // TODO: Update the pipeline key if the mesh depth settings change.
                for mesh in self
                    .meshes
                    .iter_mut()
                    .filter(|m| m.material_label == material.material_label)
                {
                    // TODO: Should this ever set the key to some if not present?
                    if let Some(old_key) = match material_type {
                        MaterialType::Model => Some(&mut mesh.pipeline_key),
                        MaterialType::Ditto => mesh.metamon_pipeline_key.as_mut(),
                        MaterialType::Light => mesh.light_pipeline_key.as_mut(),
                        MaterialType::Dark => mesh.dark_pipeline_key.as_mut(),
                    } {
                        let new_key = old_key.with_material(Some(material));
                        self.pipelines
                            .entry(new_key.clone())
                            .or_insert_with(|| pipeline(device, shared_data, &new_key));

                        // Update the pipeline key for associated RenderMeshes.
                        *old_key = new_key;
                    }
                }

                let data = material_data(device, material, &self.textures, shared_data);
                (material.material_label.clone(), data)
            })
            .collect()
    }

    /// Apply skeletal and material animations for this model.
    ///
    /// If `should_loop` is true, `frame` values less than `0.0`
    /// or greater than the max frame count for each animation will wrap around.
    pub fn apply_anims<'a>(
        &mut self,
        queue: &wgpu::Queue,
        anims: impl Iterator<Item = &'a AnimData> + Clone,
        skel: Option<&SkelData>,
        matl: Option<&MatlData>,
        metamon_matl: Option<&MatlData>,
        light_matl: Option<&MatlData>,
        dark_matl: Option<&MatlData>,
        hlpb: Option<&HlpbData>,
        shared_data: &SharedRenderData,
        current_frame: f32,
        should_loop: bool,
    ) {
        // Update the buffers associated with each skel.
        // This avoids updating per mesh object and allocating new buffers.
        let start = std::time::Instant::now();

        // TODO: Restructure this to iterate the animations only once?
        for anim in anims.clone() {
            let anim_current_frame = anim_frame(current_frame, should_loop, anim);

            animate_visibility(anim, anim_current_frame, &mut self.meshes);

            // TODO: Does this even need the original matl?
            if let Some(matl) = matl {
                self.update_material_uniforms(
                    queue,
                    anim,
                    anim_current_frame,
                    matl,
                    shared_data,
                    MaterialType::Model,
                );
            }
            if let Some(matl) = metamon_matl {
                self.update_material_uniforms(
                    queue,
                    anim,
                    anim_current_frame,
                    matl,
                    shared_data,
                    MaterialType::Ditto,
                );
            }
            if let Some(matl) = light_matl {
                self.update_material_uniforms(
                    queue,
                    anim,
                    anim_current_frame,
                    matl,
                    shared_data,
                    MaterialType::Light,
                );
            }
            if let Some(matl) = dark_matl {
                self.update_material_uniforms(
                    queue,
                    anim,
                    anim_current_frame,
                    matl,
                    shared_data,
                    MaterialType::Dark,
                );
            }
        }

        if let Some(skel) = skel {
            animate_skel(
                &mut self.animation_transforms,
                skel,
                anims,
                hlpb,
                current_frame,
                should_loop,
            );

            queue.write_data(
                &self.transforms.skinning_transforms,
                &[self.animation_transforms.animated_world_transforms],
            );

            queue.write_data(
                &self.transforms.world_transforms,
                &self.animation_transforms.world_transforms,
            );

            // TODO: Avoid allocating here?
            let joint_transforms = joint_transforms(skel, &self.animation_transforms);
            queue.write_data(
                &self.bone_render_data.joint_world_transforms,
                &joint_transforms,
            );
        }

        self.swing_render_data.animate_collisions(
            queue,
            skel,
            &self.animation_transforms.world_transforms,
        );

        debug!("Apply Anim: {:?}", start.elapsed());
    }

    pub fn update_per_object(
        &mut self,
        queue: &wgpu::Queue,
        current_frame: f32,
        render_settings: &RenderSettings,
        lighting_anim: Option<&AnimData>,
    ) {
        // TODO: Also take the lightset data.
        let stage_uniforms = lighting_anim
            .map(|anim| animate_lighting(anim, current_frame))
            .unwrap_or_else(StageUniforms::training);
        queue.write_data(
            &self.per_object_buffer,
            &[per_object(
                current_frame,
                render_settings,
                &stage_uniforms,
                self.lightset,
                self.is_stage,
            )],
        );
    }

    pub fn update_per_world(
        &mut self,
        queue: &wgpu::Queue,
        camera: &CameraTransforms,
        skel: Option<&SkelData>,
        skinning_settings: &SkinningSettings,
    ) {
        for mesh in &self.meshes {
            let mut world_matrix = Mat4::IDENTITY;
            if let Some(skel) = skel {
                if let Some(parent_index) = mesh.parent_bone_index {
                    if let Some(parent_bone) = skel.bones.get(parent_index) {
                        let parent_world_transform = if skinning_settings.enable_parenting {
                            self.animation_transforms.world_transforms[parent_index]
                        } else {
                            Mat4::IDENTITY
                        };

                        world_matrix = apply_billboarding(
                            parent_world_transform,
                            camera.model_view_matrix,
                            parent_bone.billboard_type,
                        )
                    }
                }
            }
            queue.write_data(&mesh.per_world_buffer, &[per_world(world_matrix)]);
        }
    }

    /// Creates the data for rendering the collisions in `swing_prc`.
    /// This method should be called once to initialize the swing collisions
    /// and any time collisions in the PRC are added, edited, or removed.
    /// Swing collisions are animated automatically in [RenderModel::apply_anims].
    pub fn recreate_swing_collisions(
        &mut self,
        device: &wgpu::Device,
        swing_prc: &SwingPrc,
        skel: Option<&SkelData>,
    ) {
        self.swing_render_data.update_collisions(
            device,
            swing_prc,
            skel,
            &self.animation_transforms.world_transforms,
        );
    }

    fn update_material_uniforms(
        &mut self,
        queue: &wgpu::Queue,
        anim: &AnimData,
        frame: f32,
        matl: &MatlData,
        shared_data: &SharedRenderData,
        material_type: MaterialType,
    ) {
        // Get a list of changed materials.
        // TODO: Avoid per frame allocations here?
        let animated_materials = animate_materials(anim, frame, &matl.entries);

        let materials_to_update = match material_type {
            MaterialType::Model => &mut self.material_by_label,
            MaterialType::Ditto => &mut self.metamon_material_by_label,
            MaterialType::Light => &mut self.light_material_by_label,
            MaterialType::Dark => &mut self.dark_material_by_label,
        };

        for material in animated_materials {
            materials_to_update
                .entry(material.material_label.clone())
                .and_modify(|material_data| {
                    material_data.update(queue, &material, &shared_data.database);
                });
        }
    }

    pub(crate) fn draw_skeleton<'a>(
        &'a self,
        bone_buffers: &'a BoneBuffers,
        render_pass: &mut wgpu::RenderPass<'a>,
        camera_bind_group: &'a crate::shader::skeleton::bind_groups::BindGroup0,
        bone_pipelines: &'a BonePipelines,
        draw_bone_axes: bool,
    ) {
        self.draw_joints(
            bone_buffers,
            render_pass,
            camera_bind_group,
            &bone_pipelines.joint_pipeline,
        );

        // Draw the bones after to cover up the geometry at the ends of the joints.
        self.draw_bones(
            bone_buffers,
            render_pass,
            camera_bind_group,
            &bone_pipelines.bone_pipeline,
        );

        if draw_bone_axes {
            self.draw_bone_axes(
                bone_buffers,
                render_pass,
                camera_bind_group,
                &bone_pipelines.bone_axes_pipeline,
            )
        }
    }

    pub(crate) fn draw_skeleton_silhouette<'a>(
        &'a self,
        bone_buffers: &'a BoneBuffers,
        render_pass: &mut wgpu::RenderPass<'a>,
        camera_bind_group: &'a crate::shader::skeleton::bind_groups::BindGroup0,
        bone_pipelines: &'a BonePipelines,
    ) {
        self.draw_joints(
            bone_buffers,
            render_pass,
            camera_bind_group,
            &bone_pipelines.joint_silhouette_pipeline,
        );

        // Draw the bones after to cover up the geometry at the ends of the joints.
        self.draw_bones(
            bone_buffers,
            render_pass,
            camera_bind_group,
            &bone_pipelines.bone_silhouette_pipeline,
        );
    }

    fn draw_joints<'a>(
        &'a self,
        bone_buffers: &'a BoneBuffers,
        render_pass: &mut wgpu::RenderPass<'a>,
        camera_bind_group: &'a crate::shader::skeleton::bind_groups::BindGroup0,
        skeleton_pipeline: &'a wgpu::RenderPipeline,
    ) {
        self.draw_skel_inner(
            render_pass,
            skeleton_pipeline,
            &bone_buffers.joint_buffers,
            camera_bind_group,
            &self.bone_render_data.joint_data,
        );
    }

    fn draw_bones<'a>(
        &'a self,
        bone_buffers: &'a BoneBuffers,
        render_pass: &mut wgpu::RenderPass<'a>,
        camera_bind_group: &'a crate::shader::skeleton::bind_groups::BindGroup0,
        skeleton_pipeline: &'a wgpu::RenderPipeline,
    ) {
        // TODO: Instancing?
        self.draw_skel_inner(
            render_pass,
            skeleton_pipeline,
            &bone_buffers.bone_buffers,
            camera_bind_group,
            &self.bone_render_data.bone_data,
        );
    }

    fn draw_bone_axes<'a>(
        &'a self,
        bone_buffers: &'a BoneBuffers,
        render_pass: &mut wgpu::RenderPass<'a>,
        camera_bind_group: &'a crate::shader::skeleton::bind_groups::BindGroup0,
        axes_pipeline: &'a wgpu::RenderPipeline,
    ) {
        // TODO: Instancing?
        self.draw_skel_inner(
            render_pass,
            axes_pipeline,
            &bone_buffers.axes_buffers,
            camera_bind_group,
            &self.bone_render_data.bone_data,
        );
    }

    fn draw_skel_inner<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        pipeline: &'a wgpu::RenderPipeline,
        buffers: &'a IndexedMeshBuffers,
        camera_bind_group: &'a crate::shader::skeleton::bind_groups::BindGroup0,
        bone_data_bind_group: &'a crate::shader::skeleton::bind_groups::BindGroup1,
    ) {
        render_pass.set_pipeline(pipeline);
        buffers.set(render_pass);

        for bind_group2 in &self.bone_render_data.bone_bind_groups {
            crate::shader::skeleton::set_bind_groups(
                render_pass,
                camera_bind_group,
                bone_data_bind_group,
                bind_group2,
            );
            render_pass.draw_indexed(0..buffers.index_count, 0, 0..1);
        }
    }

    pub(crate) fn draw_swing(
        &self,
        render_pass: &mut wgpu::RenderPass<'_>,
        swing_pipeline: &wgpu::RenderPipeline,
        swing_camera_bind_group: &crate::shader::swing::bind_groups::BindGroup0,
        hidden_collisions: &HashSet<u64>,
    ) {
        // TODO: Is it noticeably more efficient to batch shapes together?
        draw_swing_collisions(
            &self.swing_render_data,
            render_pass,
            swing_pipeline,
            swing_camera_bind_group,
            hidden_collisions,
        );
    }

    fn draw_mesh<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        mesh: &RenderMesh,
        bind_group0: &'a crate::shader::model::bind_groups::BindGroup0,
        bind_group1: &'a crate::shader::model::bind_groups::BindGroup1,
        bind_group2: &'a crate::shader::model::bind_groups::BindGroup2,
    ) {
        // Prevent potential validation error from empty meshes.
        if mesh.vertex_index_count > 0 {
            crate::shader::model::set_bind_groups(
                render_pass,
                bind_group0,
                bind_group1,
                bind_group2,
                &mesh.per_mesh_bind_group,
            );

            if self.set_mesh_buffers(render_pass, mesh).is_some() {
                render_pass.draw_indexed(0..mesh.vertex_index_count as u32, 0, 0..1);
            }
        }
    }

    pub(crate) fn draw_meshes<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        per_frame_bind_group: &'a crate::shader::model::bind_groups::BindGroup0,
        shader_database: &ShaderDatabase,
        invalid_shader_pipeline: &'a wgpu::RenderPipeline,
        invalid_attributes_pipeline: &'a wgpu::RenderPipeline,
        pass: &str,
        material_type: MaterialType,
    ) {
        // TODO: How to store all data in RenderModel but still draw sorted meshes?
        // TODO: Does sort bias only effect meshes within a model or the entire pass?
        // TODO: Test in game and add test cases for sorting.

        // The numshexb can disable rendering of some meshes.
        // This allows invisible meshes to still cast shadows.
        for mesh in self
            .meshes
            .iter()
            .filter(|m| m.is_visible && m.meshex_flags.draw_model)
        {
            let material = self.get_material_by_type(material_type, mesh);

            // Meshes with no modl entry or an entry with an invalid material label are skipped entirely in game.
            // If the material entry is deleted from the matl, the mesh is also skipped.
            if let Some(material) = material {
                if material.shader_label.ends_with(pass) {
                    // TODO: Does the invalid shader pipeline take priority?
                    if let Some(program) = shader_database.get(&material.shader_label) {
                        if program.has_required_attributes(&mesh.attribute_names) {
                            let pipeline_key = pipeline_key(mesh, material_type);
                            // TODO: Don't assume the pipeline exists?
                            render_pass.set_pipeline(&self.pipelines[pipeline_key]);
                        } else {
                            render_pass.set_pipeline(invalid_attributes_pipeline);
                        }
                    } else {
                        // TODO: Does this include invalid tags?
                        render_pass.set_pipeline(invalid_shader_pipeline);
                    }

                    self.draw_mesh(
                        render_pass,
                        mesh,
                        per_frame_bind_group,
                        &self.per_model_bind_group,
                        &material.material_uniforms_bind_group,
                    );
                }
            }
        }
    }

    fn get_material_by_type(
        &self,
        material_type: MaterialType,
        mesh: &RenderMesh,
    ) -> Option<&Material> {
        // TODO: Should this use a fallback if a ditto, light, or dark material is missing?
        match material_type {
            MaterialType::Model => self.material_by_label.get(&mesh.material_label),
            MaterialType::Ditto => self.metamon_material_by_label.get(&mesh.material_label),
            MaterialType::Light => self.light_material_by_label.get(&mesh.material_label),
            MaterialType::Dark => self.dark_material_by_label.get(&mesh.material_label),
        }
    }

    pub(crate) fn draw_meshes_material_mask<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        per_frame_bind_group: &'a crate::shader::model::bind_groups::BindGroup0,
        material_label: &str,
        material_type: MaterialType,
    ) {
        // TODO: Show hidden meshes?
        for mesh in self
            .meshes
            .iter()
            .filter(|m| m.is_visible && m.material_label == material_label)
        {
            // Use a default to still show the material even if missing data.
            let material = self
                .get_material_by_type(material_type, mesh)
                .unwrap_or(&self.default_material_data);

            // TODO: add a default pipeline for material masks.
            if let Some(pipeline) = self
                .material_mask_pipeline_by_shader_label
                .get(&material.shader_label)
            {
                render_pass.set_pipeline(pipeline);
                self.draw_mesh(
                    render_pass,
                    mesh,
                    per_frame_bind_group,
                    &self.per_model_bind_group,
                    &material.material_uniforms_bind_group,
                );
            }
        }
    }

    pub(crate) fn draw_meshes_debug<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        per_frame_bind_group: &'a crate::shader::model::bind_groups::BindGroup0,
    ) {
        // Assume the pipeline is already set.
        for mesh in self.meshes.iter().filter(|m| m.is_visible) {
            // Models should always show up in debug mode.
            let material_data = self
                .material_by_label
                .get(&mesh.material_label)
                .unwrap_or(&self.default_material_data);

            self.draw_mesh(
                render_pass,
                mesh,
                per_frame_bind_group,
                &self.per_model_bind_group,
                &material_data.material_uniforms_bind_group,
            );
        }
    }

    pub(crate) fn draw_meshes_silhouettes<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        per_frame_bind_group: &'a crate::shader::model::bind_groups::BindGroup0,
    ) -> bool {
        // Assume the pipeline is already set.
        let mut active = false;
        for mesh in self
            .meshes
            .iter()
            .filter(|m| m.is_selected || self.is_selected)
        {
            // Use defaults to still render outlines for models with missing materials.
            self.draw_mesh(
                render_pass,
                mesh,
                per_frame_bind_group,
                &self.per_model_bind_group,
                &self.default_material_data.material_uniforms_bind_group,
            );
            active = true;
        }
        active
    }

    pub(crate) fn draw_meshes_uv<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        per_frame_bind_group: &'a crate::shader::model::bind_groups::BindGroup0,
    ) {
        // Assume the pipeline is already set.
        for mesh in self.meshes.iter().filter(|m| m.is_selected) {
            self.draw_mesh(
                render_pass,
                mesh,
                per_frame_bind_group,
                &self.per_model_bind_group,
                &self.default_material_data.material_uniforms_bind_group,
            );
        }
    }

    pub(crate) fn bone_names_animated_world_transforms(
        &self,
    ) -> impl Iterator<Item = (&String, glam::Mat4)> {
        self.bone_names.iter().enumerate().map(|(i, name)| {
            let transform = *self
                .animation_transforms
                .world_transforms
                .get(i)
                .unwrap_or(&glam::Mat4::IDENTITY);

            (name, transform)
        })
    }

    fn set_mesh_buffers<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        mesh: &RenderMesh,
    ) -> Option<()> {
        // TODO: report error for empty meshes?
        render_pass.set_vertex_buffer(
            0,
            mesh.access
                .buffer0
                .slice(&self.mesh_buffers.vertex_buffer0)?,
        );
        render_pass.set_vertex_buffer(
            1,
            mesh.access
                .buffer1
                .slice(&self.mesh_buffers.vertex_buffer1)?,
        );
        render_pass.set_index_buffer(
            mesh.access.indices.slice(&self.mesh_buffers.index_buffer)?,
            wgpu::IndexFormat::Uint32,
        );
        Some(())
    }

    pub(crate) fn draw_meshes_depth<'a>(
        &'a self,
        render_pass: &mut wgpu::RenderPass<'a>,
        per_frame_bind_group: &'a crate::shader::model::bind_groups::BindGroup0,
        material_type: MaterialType,
    ) {
        // Assume only shared bind groups for all meshes.
        per_frame_bind_group.set(render_pass);
        self.per_model_bind_group.set(render_pass);

        // The numshexb can disable shadows for transparent models or special effects.
        for mesh in self
            .meshes
            .iter()
            .filter(|m| m.is_visible && m.meshex_flags.cast_shadow)
        {
            if let Some(material) = self.get_material_by_type(material_type, mesh) {
                self.draw_mesh(
                    render_pass,
                    mesh,
                    per_frame_bind_group,
                    &self.per_model_bind_group,
                    &material.material_uniforms_bind_group,
                );
            }
        }
    }
}

fn apply_billboarding(
    parent_world_transform: Mat4,
    view: Mat4,
    billboard_type: BillboardType,
) -> Mat4 {
    // Billboard matrices use rotation matrices constructed from basis vectors.
    // Billboard types affect the right (x+), up (y+), and look (z+) vectors.
    // Billboards aligned to the viewpoint
    // https://nehe.gamedev.net/article/billboarding_how_to/18011/
    // https://www.flipcode.com/archives/Billboarding-Excerpt_From_iReal-Time_Renderingi_2E.shtml
    // TODO: reduce repetition
    match billboard_type {
        BillboardType::Disabled => parent_world_transform,
        BillboardType::XAxisViewpointAligned => {
            // Start with the inverse since shaders do view * world * pos.
            let mut transform = Mat4::from_mat3(Mat3::from_mat4(view).inverse());

            // Calculate a look vector to face the camera.
            let look = (view.col(3).xyz() - parent_world_transform.col(3).xyz())
                .normalize()
                .extend(0.0);

            // Fix only the X-axis.
            let right = view.col(0);

            // Construct the remaining vector for the orthornomal basis.
            let up = look.xyz().cross(right.xyz()).normalize().extend(0.0);

            let billboard = Mat4::from_cols(right, up, look, Vec4::W);
            transform *= billboard;

            // Use the translation from the parent bone.
            *transform.col_mut(3) = parent_world_transform.col(3);

            transform
        }
        BillboardType::YAxisViewpointAligned => {
            // Start with the inverse since shaders do view * world * pos.
            let mut transform = Mat4::from_mat3(Mat3::from_mat4(view).inverse());

            // Calculate a look vector to face the camera.
            let look = (view.col(3).xyz() - parent_world_transform.col(3).xyz())
                .normalize()
                .extend(0.0);

            // Fix only the Y-axis.
            let up = view.col(1);

            // Construct the remaining vector for the orthornomal basis.
            let right = look.xyz().cross(up.xyz()).normalize().extend(0.0);

            let billboard = Mat4::from_cols(right, up, look, Vec4::W);
            transform *= billboard;

            // Use the translation from the parent bone.
            *transform.col_mut(3) = parent_world_transform.col(3);

            transform
        }
        BillboardType::Unk3 => parent_world_transform,
        BillboardType::XYAxisViewpointAligned => {
            // Start with the inverse since shaders do view * world * pos.
            let mut transform = Mat4::from_mat3(Mat3::from_mat4(view).inverse());

            // Calculate a look vector to face the camera.
            let look = (view.col(3).xyz() - parent_world_transform.col(3).xyz())
                .normalize()
                .extend(0.0);
            // Use a temporary up vector.
            let right = view.col(1).xyz().cross(look.xyz()).normalize().extend(0.0);

            // Construct the final up vector.
            let up = look.xyz().cross(right.xyz()).normalize().extend(0.0);

            // Keep the camera look direction with the X-axis and Y-axis fixed.
            let billboard = Mat4::from_cols(right, up, look, Vec4::W);
            transform *= billboard;

            // Use the translation from the parent bone.
            *transform.col_mut(3) = parent_world_transform.col(3);

            transform
        }
        BillboardType::YAxisViewPlaneAligned => {
            // Start with the inverse since shaders do view * world * pos.
            let mut transform = Mat4::from_mat3(Mat3::from_mat4(view).inverse());

            // Fix only the Y-axis.
            let billboard = Mat4::from_cols(Vec4::X, view.col(1), view.col(2), Vec4::W);
            transform *= billboard;

            // Use the translation from the parent bone.
            *transform.col_mut(3) = parent_world_transform.col(3);

            transform
        }
        BillboardType::XYAxisViewPlaneAligned => {
            // Start with the inverse since shaders do view * world * pos.
            let mut transform = Mat4::from_mat3(Mat3::from_mat4(view).inverse());

            // Keep the camera look direction with the X-axis and Y-axis fixed.
            let billboard = Mat4::from_cols(Vec4::X, Vec4::Y, view.col(2), Vec4::W);
            transform *= billboard;

            // Use the translation from the parent bone.
            *transform.col_mut(3) = parent_world_transform.col(3);

            transform
        }
    }
}

fn pipeline_key(mesh: &RenderMesh, material_type: MaterialType) -> &PipelineKey {
    match material_type {
        MaterialType::Model => &mesh.pipeline_key,
        // Use the model.numatb pipeline as a fallback since only fighters will support these.
        MaterialType::Ditto => mesh
            .metamon_pipeline_key
            .as_ref()
            .unwrap_or(&mesh.pipeline_key),
        MaterialType::Light => mesh
            .light_pipeline_key
            .as_ref()
            .unwrap_or(&mesh.pipeline_key),
        MaterialType::Dark => mesh
            .dark_pipeline_key
            .as_ref()
            .unwrap_or(&mesh.pipeline_key),
    }
}

pub fn dispatch_skinning<'a>(
    meshes: &'a [RenderMesh],
    compute_pass: &mut wgpu::ComputePass<'a>,
    bind_group3: &'a crate::shader::skinning::bind_groups::BindGroup3,
) {
    // Assume the pipeline is already set.
    for mesh in meshes {
        crate::shader::skinning::set_bind_groups(
            compute_pass,
            &mesh.skinning_bind_group,
            &mesh.skinning_transforms_bind_group,
            &mesh.mesh_object_info_bind_group,
            bind_group3,
        );

        // Round up with ceil to avoid skipping vertices.
        let [workgroup_x, _, _] = crate::shader::skinning::compute::MAIN_WORKGROUP_SIZE;
        let workgroup_count = (mesh.vertex_count as f64 / workgroup_x as f64).ceil() as u32;
        compute_pass.dispatch_workgroups(workgroup_count, 1, 1);
    }
}

// Data taken from mario c00 face on training stage.
// TODO: How much of this needs to be updated dynamically?
pub(crate) fn per_object(
    current_frame: f32,
    settings: &RenderSettings,
    stage_uniforms: &StageUniforms,
    lightset: u32,
    is_stage: bool,
) -> crate::shader::model::PerObject {
    // Advancing by 1 frame in training mode increases the value by 1.0 / 60.0.
    // TODO: This is only not zero for models with UV scroll animations.
    // TODO: Should this take the playback speed into account?
    let current_time_seconds = current_frame / 60.0;

    // TODO: Include other ink colors from /fighter/common/param/effect.prc
    let ink_color = if settings.transition_material == TransitionMaterial::Ink {
        vec4(0.758027, 0.115859, 0.04, settings.transition_factor)
    } else {
        Vec4::ZERO
    };

    // Match on the transition type since metal and ink can't both be active at once.
    let change_metal = vec4(
        if matches!(
            settings.transition_material,
            TransitionMaterial::MetalBox | TransitionMaterial::Gold
        ) {
            settings.transition_factor
        } else {
            0.0
        },
        if settings.transition_material == TransitionMaterial::Gold {
            1.0
        } else {
            0.0
        },
        1.0,
        0.0,
    );

    let light = if is_stage {
        if let Some(light) = stage_uniforms.light_stage.get(lightset as usize) {
            light
        } else {
            // TODO: Why do some stage models have lightset indices of 10?
            error!("Invalid lightset index {lightset}");
            &stage_uniforms.light_stage[0]
        }
    } else {
        &stage_uniforms.light_chr
    };

    let light_dir_color1 = light.color;
    // TODO: Why does this need to be flipped?
    let light_dir1 = -light.direction;

    crate::shader::model::PerObject {
        light_map_matrix: Mat4::IDENTITY,
        blink_color: vec4(1.0, 1.0, 1.0, 0.0),
        g_constant_volume: vec4(1.0, 1.0, 1.0, 1.0),
        g_constant_offset: vec4(0.0, 0.0, 0.0, 0.0),
        uv_scroll_counter: vec4(current_time_seconds, 0.0, 0.0, 0.0),
        spycloak_params: vec4(0.0, 0.0, 0.0, 0.0),
        compress_param: vec4(1.0, 0.0, 0.0, 1.0),
        g_fresnel_color: vec4(1.5, 1.5, 1.5, 1.0),
        costume_skin_color: vec4(1.0, 0.82745, 0.67843, 0.0),
        outline_color: vec4(0.0, 0.0, 0.0, 0.0),
        light_dir_color1,
        light_dir1,
        shadow_map_param: vec4(0.001, 0.0, 0.0, 0.0),
        char_shadow_color: vec4(1.0, 1.0, 1.0, 0.0),
        bg_shadow_color: vec4(0.70, 0.70, 0.70, 0.0),
        silhouette_far_color: vec3(0.25, 0.25, 0.25),
        pad: 0.0,
        c_ar: vec4(0.14186, 0.04903, -0.082, 1.11054),
        c_ag: vec4(0.14717, 0.03699, -0.08283, 1.11036),
        c_ab: vec4(0.1419, 0.04334, -0.08283, 1.11018),
        change_metal,
        burn_color: vec4(2.0, 0.20, 0.10, 0.0),
        ink_color,
        flashing_param: vec4(1.0, 0.0, 0.0, 1.0),
        char_color_grading: vec4(1.0, 1.0, 50.0, 1.0),
    }
}

fn per_world(world_matrix: Mat4) -> crate::shader::model::PerWorldCBuffer {
    crate::shader::model::PerWorldCBuffer {
        world_matrix,
        world_inverse_matrix: world_matrix.inverse(),
        m_is_shadow_caster: ivec4(0, 0, 0, 0),
    }
}
