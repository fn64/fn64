//! GPU-side Presentation-only HD texture cache and `@group(1)` bind-group
//! manager for `TrianglePipelineRenderer`.
//!
//! Strictly presentation-only: never bound to exact single-sample or compute
//! guest-RDRAM pipelines.

use std::collections::{HashMap, HashSet};

use super::{TriangleFixture, COLOR_FORMAT};
use crate::texture_pack::{
    compute_admitted_rt64_v5_hash, compute_rice_tile_key, decode_tmem_tile, DumpEnqueueStatus,
    OverrideLoadStatus, OverrideLookupKey, ResolvedTileGeometry, RiceTileHash, TextureHash,
    TextureOverrideImage, TexturePackControl,
};
use crate::tmem::TileBindingParams;
use crate::{PresentationFidelity, PresentationSpriteFilter, PresentationTextureFilter};

/// Hard cap on simultaneously resident HD replacement GPU textures.
const MAX_CACHED_HD_TEXTURES: usize = 256;
/// Hard cap on cached `@group(1)` HD bind groups across runtime sampler toggles.
const MAX_CACHED_HD_BIND_GROUPS: usize = MAX_CACHED_HD_TEXTURES * 4;
/// Hard cap on cached `(tmem_pool_key, tile_binding) -> TextureHash` entries.
const MAX_TILE_HASH_CACHE_ENTRIES: usize = 2048;

const HD_TEXTURE_PARAMS_BYTES: u64 = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct HdSamplerKey {
    address_u: wgpu::AddressMode,
    address_v: wgpu::AddressMode,
    linear: bool,
    anisotropy_clamp: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct HdBindGroupKey {
    lookup_key: OverrideLookupKey,
    sampler: HdSamplerKey,
    geometry: ResolvedTileGeometry,
}

#[derive(Clone, Copy)]
struct CachedTileHashes {
    native_hash: TextureHash,
    geometry: ResolvedTileGeometry,
    rt64_hash: Option<Option<u64>>,
    rice_hash: Option<Option<RiceTileHash>>,
}

struct CachedHdTexture {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    last_use: u64,
}

pub(super) struct HdTextureGpuCache {
    pub(super) bind_group_layout: wgpu::BindGroupLayout,
    pub(super) default_bind_group: wgpu::BindGroup,
    samplers: HashMap<HdSamplerKey, wgpu::Sampler>,
    tile_hash_cache: HashMap<(u32, u64, TileBindingParams), Option<CachedTileHashes>>,
    uploaded_textures: HashMap<OverrideLookupKey, CachedHdTexture>,
    bind_groups: HashMap<HdBindGroupKey, wgpu::BindGroup>,
    failed_keys: HashSet<OverrideLookupKey>,
    observed_in_gen: HashSet<(u32, u64, TileBindingParams)>,
    overrides_generation: u64,
    dump_generation: u64,
    use_tick: u64,
}

fn hd_texture_params_bytes(enabled: bool, geom: ResolvedTileGeometry) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..4].copy_from_slice(&u32::from(enabled).to_le_bytes());
    out[4..8].copy_from_slice(&(geom.width as f32).to_le_bytes());
    out[8..12].copy_from_slice(&(geom.height as f32).to_le_bytes());
    out[12..16].copy_from_slice(&(geom.clamp_width as f32).to_le_bytes());
    out[16..20].copy_from_slice(&(geom.clamp_height as f32).to_le_bytes());
    out
}

fn address_mode_for_axis(
    mask: u32,
    clamp_bit: bool,
    mirror_bit: bool,
    base_dim: u32,
    clamp_dim: u32,
) -> wgpu::AddressMode {
    if mask == 0 || (clamp_bit && clamp_dim <= base_dim) {
        wgpu::AddressMode::ClampToEdge
    } else if mirror_bit {
        wgpu::AddressMode::MirrorRepeat
    } else {
        wgpu::AddressMode::Repeat
    }
}

impl HdTextureGpuCache {
    pub(super) fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("fn64-presentation-hd-texture-bind-group-layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(HD_TEXTURE_PARAMS_BYTES),
                    },
                    count: None,
                },
            ],
        });

        let dummy_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("fn64-presentation-hd-dummy-texture"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: COLOR_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            dummy_texture.as_image_copy(),
            &[0, 0, 0, 0],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            dummy_texture.size(),
        );
        let dummy_view = dummy_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let default_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("fn64-presentation-hd-dummy-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let dummy_params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-hd-dummy-params"),
            size: HD_TEXTURE_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(
            &dummy_params,
            0,
            &hd_texture_params_bytes(
                false,
                ResolvedTileGeometry {
                    width: 1,
                    height: 1,
                    clamp_width: 1,
                    clamp_height: 1,
                },
            ),
        );
        let default_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-presentation-hd-default-bind-group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&dummy_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&default_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: dummy_params.as_entire_binding(),
                },
            ],
        });

        Self {
            bind_group_layout,
            default_bind_group,
            samplers: HashMap::new(),
            tile_hash_cache: HashMap::new(),
            uploaded_textures: HashMap::new(),
            bind_groups: HashMap::new(),
            failed_keys: HashSet::new(),
            observed_in_gen: HashSet::new(),
            overrides_generation: 0,
            dump_generation: 0,
            use_tick: 0,
        }
    }

    fn sync_generations(&mut self, overrides_generation: u64, dump_generation: u64) {
        if self.overrides_generation != overrides_generation {
            self.uploaded_textures.clear();
            self.bind_groups.clear();
            self.failed_keys.clear();
            self.overrides_generation = overrides_generation;
        }
        if self.dump_generation != dump_generation {
            self.observed_in_gen.clear();
            self.dump_generation = dump_generation;
        }
    }

    /// Resolve `@group(1)` for one presentation draw, performing cached TMEM
    /// hashing, optional non-blocking async texture dumping, and non-blocking
    /// HD override lookup/upload/binding.
    ///
    /// A host-replay fixture for a `CycleType::Copy` draw carries a combiner
    /// that reads `TEXEL0`, so `references_texels_in_first_cycle()` is exact
    /// for every presentation fixture.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_for_draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture_pack: Option<&TexturePackControl>,
        pool_key: (u32, u64),
        fixture: &TriangleFixture,
        fidelity: PresentationFidelity,
        max_anisotropy: u16,
    ) -> wgpu::BindGroup {
        let Some(pack) = texture_pack else {
            return self.default_bind_group.clone();
        };
        self.sync_generations(pack.overrides_generation(), pack.dump_generation());
        if !pack.has_active_work()
            || !fixture.combine_params.references_texels_in_first_cycle()
            || fixture.tile_binding.bound == 0
        {
            return self.default_bind_group.clone();
        }

        let original_tile = fixture.tile_binding;
        let tile = original_tile.with_presentation_row_stride_clamp();
        let cache_key = (pool_key.0, pool_key.1, tile);
        let original_obs_key = (pool_key.0, pool_key.1, original_tile);
        let capture = pack.dump_enabled() && !self.observed_in_gen.contains(&original_obs_key);
        let mut record = |hash, decoded| {
            let status =
                pack.enqueue_bound_tile_for_dump(&fixture.tmem, original_tile, hash, decoded);
            if matches!(
                status,
                DumpEnqueueStatus::Queued | DumpEnqueueStatus::AlreadySeen
            ) {
                if self.observed_in_gen.len() >= MAX_TILE_HASH_CACHE_ENTRIES {
                    self.observed_in_gen.clear();
                }
                self.observed_in_gen.insert(original_obs_key);
            }
        };
        let need_rt64 = pack.has_rt64_overrides();
        let need_rice = pack.has_rice_overrides();
        let resolved = if let Some(cached_slot) = self.tile_hash_cache.get_mut(&cache_key) {
            if let Some(cached) = cached_slot.as_mut() {
                if capture {
                    if let Ok((decoded, _)) = decode_tmem_tile(&fixture.tmem, tile) {
                        record(cached.native_hash, decoded);
                    }
                }
                if need_rt64 && cached.rt64_hash.is_none() {
                    cached.rt64_hash = Some(
                        compute_admitted_rt64_v5_hash(&fixture.tmem, original_tile)
                            .ok()
                            .map(|h| h.hash),
                    );
                }
                if need_rice && cached.rice_hash.is_none() {
                    cached.rice_hash = Some(compute_rice_tile_key(&fixture.tmem, tile).ok());
                }
            }
            *cached_slot
        } else {
            if self.tile_hash_cache.len() >= MAX_TILE_HASH_CACHE_ENTRIES {
                self.tile_hash_cache.clear();
            }
            let computed = match decode_tmem_tile(&fixture.tmem, tile) {
                Ok((decoded, geom)) => {
                    let native_hash = TextureHash::from_decoded(&decoded);
                    if capture {
                        record(native_hash, decoded);
                    }
                    let rt64_hash = need_rt64.then(|| {
                        compute_admitted_rt64_v5_hash(&fixture.tmem, original_tile)
                            .ok()
                            .map(|h| h.hash)
                    });
                    let rice_hash =
                        need_rice.then(|| compute_rice_tile_key(&fixture.tmem, tile).ok());
                    Some(CachedTileHashes {
                        native_hash,
                        geometry: geom,
                        rt64_hash,
                        rice_hash,
                    })
                }
                Err(_) => None,
            };
            self.tile_hash_cache.insert(cache_key, computed);
            computed
        };

        let Some(tile_hashes) = resolved else {
            return self.default_bind_group.clone();
        };
        let geom = tile_hashes.geometry;
        if !pack.overrides_enabled() {
            return self.default_bind_group.clone();
        }

        let (lookup_key, status) = pack.poll_or_request_tile_override(
            tile_hashes.native_hash,
            tile_hashes.rt64_hash.flatten(),
            tile_hashes.rice_hash.flatten(),
        );
        if self.failed_keys.contains(&lookup_key) {
            return self.default_bind_group.clone();
        }

        self.use_tick = self.use_tick.wrapping_add(1);
        let tick = self.use_tick;
        if let Some(entry) = self.uploaded_textures.get_mut(&lookup_key) {
            entry.last_use = tick;
        } else {
            match status {
                OverrideLoadStatus::Ready(image) => {
                    self.evict_if_full();
                    let uploaded = upload_override_texture(device, queue, lookup_key, &image, tick);
                    self.uploaded_textures.insert(lookup_key, uploaded);
                }
                OverrideLoadStatus::Pending | OverrideLoadStatus::NotIndexed => {
                    return self.default_bind_group.clone();
                }
                OverrideLoadStatus::Failed(err) => {
                    eprintln!(
                        "[fn64-render-wgpu] failed to load HD texture override {lookup_key}: {err}"
                    );
                    self.failed_keys.insert(lookup_key);
                    return self.default_bind_group.clone();
                }
            }
        }

        let anisotropy_clamp = fidelity
            .anisotropy
            .effective_sampler_clamp(max_anisotropy, fidelity.texture_filter);
        // WebGPU requires Linear mag/min/mipmap whenever `anisotropy_clamp > 1`.
        // Under Authentic mode, point-sampled sprites with `sprite_filter == Off`
        // (or 3D non-rect draws under `Smart2d`) keep crisp nearest sampling
        // (clamping anisotropy to 1 below).
        let linear = match fidelity.texture_filter {
            PresentationTextureFilter::Nearest => false,
            PresentationTextureFilter::Bilinear => true,
            PresentationTextureFilter::Authentic => {
                !(fixture.point_sampling
                    && (fixture.sprite_filter == PresentationSpriteFilter::Off
                        || (!fixture.is_rect
                            && fixture.sprite_filter == PresentationSpriteFilter::Smart2d)))
            }
        };
        let sampler_key = HdSamplerKey {
            address_u: address_mode_for_axis(
                tile.mask_s,
                tile.mode_s_clamp != 0,
                tile.mode_s_mirror != 0,
                geom.width,
                geom.clamp_width,
            ),
            address_v: address_mode_for_axis(
                tile.mask_t,
                tile.mode_t_clamp != 0,
                tile.mode_t_mirror != 0,
                geom.height,
                geom.clamp_height,
            ),
            linear,
            anisotropy_clamp: if linear { anisotropy_clamp } else { 1 },
        };
        let bg_key = HdBindGroupKey {
            lookup_key,
            sampler: sampler_key,
            geometry: geom,
        };
        if let Some(existing) = self.bind_groups.get(&bg_key) {
            return existing.clone();
        }

        let sampler = self.samplers.entry(sampler_key).or_insert_with(|| {
            let filter = if sampler_key.linear {
                wgpu::FilterMode::Linear
            } else {
                wgpu::FilterMode::Nearest
            };
            let mip_filter = if sampler_key.linear {
                wgpu::MipmapFilterMode::Linear
            } else {
                wgpu::MipmapFilterMode::Nearest
            };
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("fn64-presentation-hd-sampler"),
                address_mode_u: sampler_key.address_u,
                address_mode_v: sampler_key.address_v,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: filter,
                min_filter: filter,
                mipmap_filter: mip_filter,
                anisotropy_clamp: sampler_key.anisotropy_clamp,
                ..Default::default()
            })
        });

        let params_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("fn64-presentation-hd-params"),
            size: HD_TEXTURE_PARAMS_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        queue.write_buffer(&params_buf, 0, &hd_texture_params_bytes(true, geom));

        let view = &self.uploaded_textures[&lookup_key].view;
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("fn64-presentation-hd-override-bind-group"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: params_buf.as_entire_binding(),
                },
            ],
        });
        if self.bind_groups.len() >= MAX_CACHED_HD_BIND_GROUPS {
            self.bind_groups.clear();
        }
        self.bind_groups.insert(bg_key, bind_group.clone());
        bind_group
    }

    fn evict_if_full(&mut self) {
        if self.uploaded_textures.len() < MAX_CACHED_HD_TEXTURES {
            return;
        }
        if let Some((&oldest_key, _)) = self
            .uploaded_textures
            .iter()
            .min_by_key(|(_, entry)| entry.last_use)
        {
            self.uploaded_textures.remove(&oldest_key);
            self.bind_groups.retain(|key, _| key.lookup_key != oldest_key);
        }
    }
}

fn upload_override_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    lookup_key: OverrideLookupKey,
    image: &TextureOverrideImage,
    last_use: u64,
) -> CachedHdTexture {
    let label = format!("fn64-hd-texture-{lookup_key}");
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(&label),
        size: wgpu::Extent3d {
            width: image.width(),
            height: image.height(),
            depth_or_array_layers: 1,
        },
        mip_level_count: image.mip_level_count(),
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: COLOR_FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    for (level, pixels) in image.mip_levels().iter().enumerate() {
        let mip_w = (image.width() >> level).max(1);
        let mip_h = (image.height() >> level).max(1);
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: level as u32,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(mip_w * 4),
                rows_per_image: Some(mip_h),
            },
            wgpu::Extent3d {
                width: mip_w,
                height: mip_h,
                depth_or_array_layers: 1,
            },
        );
    }
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    CachedHdTexture {
        _texture: texture,
        view,
        last_use,
    }
}
