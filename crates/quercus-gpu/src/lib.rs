//! Portable WGSL compute compiler. Group zero and slot 4 (Metal sizes)
//! are reserved by the composition ABI. No device or driver is needed.
use naga::{
	back::{hlsl, msl, spv},
	valid,
	ShaderStage::Compute,
};
#[derive(Clone, Copy, Debug)]
pub enum Target {
	Vulkan,
	Metal,
	Dx12,
}

/// Storage buffers carry tightly packed RGBA F32 pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Resource {
	Read,
	ReadWrite,
	Uniform(u32),
	Sampled2D,
	WriteRgba32,
}
pub struct Artifact {
	pub entry: String,
	pub code: Vec<u8>,
	pub workgroup: [u32; 3],
	pub bindings: Vec<(u32, Resource)>,
}

pub fn compile(source: &str, name: &str, target: Target) -> Result<Artifact, String> {
	let module = naga::front::wgsl::parse_str(source).map_err(|e| e.emit_to_string(source))?;
	let info = valid::Validator::new(
		valid::ValidationFlags::all(),
		valid::Capabilities::default(),
	)
	.validate(&module)
	.map_err(|e| e.emit_to_string(source))?;
	let (index, ep) = module
		.entry_points
		.iter()
		.enumerate()
		.find(|(_, e)| e.name == name && e.stage == Compute)
		.ok_or("missing compute entry")?;
	let mut bindings = Vec::new();
	let mut metal = msl::EntryPointResources {
		sizes_buffer: Some(4),
		..Default::default()
	};
	let mut dx = hlsl::Options {
		fake_missing_bindings: false,
		..Default::default()
	};
	for (handle, var) in module.global_variables.iter() {
		let Some(b) = var.binding else { continue };
		if !info.get_entry_point(index)[handle].is_empty() {
			use naga::{
				AddressSpace as A, ImageClass as I, ImageDimension as D, StorageAccess as S,
				TypeInner as T,
			};
			let kind = match (var.space, &module.types[var.ty].inner) {
				(
					A::Storage { access },
					T::Array {
						base,
						stride: 16,
						size: naga::ArraySize::Dynamic,
					},
				) if matches!(
					module.types[*base].inner,
					T::Vector {
						size: naga::VectorSize::Quad,
						scalar: naga::Scalar::F32
					}
				) || (b.binding == 2
					&& access == S::LOAD
					&& matches!(
						module.types[*base].inner,
						T::Vector {
							size: naga::VectorSize::Quad,
							scalar: naga::Scalar::U32
						}
					)) =>
				{
					if access.contains(S::STORE) {
						Resource::ReadWrite
					} else {
						Resource::Read
					}
				}
				(A::Uniform, T::Struct { span, .. }) => Resource::Uniform(*span),
				(
					A::Handle,
					T::Image {
						dim: D::D2,
						arrayed: false,
						class:
							I::Sampled {
								kind: naga::ScalarKind::Float,
								multi: false,
							},
					},
				) => Resource::Sampled2D,
				(
					A::Handle,
					T::Image {
						dim: D::D2,
						arrayed: false,
						class:
							I::Storage {
								format: naga::StorageFormat::Rgba32Float,
								access,
							},
					},
				) if *access == S::STORE => Resource::WriteRgba32,
				_ => return Err(format!("unsupported composition resource at {}", b.binding)),
			};
			bindings.push((b.binding, kind));
		}
		if b.group != 0 || b.binding >= 4 {
			return Err("expected group 0, bindings 0..3".into());
		}
		let slot = b.binding as u8;
		let mut map = msl::BindTarget::default();
		match module.types[var.ty].inner {
			naga::TypeInner::Image { .. } => map.texture = Some(slot),
			naga::TypeInner::Sampler { .. } => {
				return Err("sampler not part of composition ABI".into())
			}
			_ => map.buffer = Some(slot),
		}
		map.mutable = matches!(var.space,naga::AddressSpace::Storage{access} if access.contains(naga::StorageAccess::STORE));
		metal.resources.insert(b, map);
	}
	bindings.sort_unstable();
	// The D3D12 layout packs SRV, UAV and CBV register spaces independently.
	let mut next = [0u32; 3];
	for &(binding, kind) in &bindings {
		let class = match kind {
			Resource::Read | Resource::Sampled2D => 0,
			Resource::ReadWrite | Resource::WriteRgba32 => 1,
			Resource::Uniform(_) => 2,
		};
		dx.binding_map.insert(
			naga::ResourceBinding { group: 0, binding },
			hlsl::BindTarget {
				register: next[class],
				..Default::default()
			},
		);
		next[class] += 1;
	}
	let entry_point = Some((Compute, name.into()));
	let (entry, code) = match target {
		Target::Vulkan => {
			use naga::proc::BoundsCheckPolicy::ReadZeroSkipWrite;
			let mut opts = spv::Options::default();
			opts.bounds_check_policies.buffer = ReadZeroSkipWrite;
			opts.bounds_check_policies.index = ReadZeroSkipWrite;
			opts.bounds_check_policies.image_load = ReadZeroSkipWrite;
			let words = spv::write_vec(
				&module,
				&info,
				&opts,
				Some(&spv::PipelineOptions {
					shader_stage: Compute,
					entry_point: name.into(),
				}),
			)
			.map_err(|e| e.to_string())?;
			(
				name.into(),
				words.into_iter().flat_map(u32::to_le_bytes).collect(),
			)
		}
		Target::Metal => {
			let opts = msl::Options {
				lang_version: (2, 3),
				fake_missing_bindings: false,
				per_entry_point_map: [(name.into(), metal)].into(),
				..Default::default()
			};
			let (text, meta) = msl::write_string(
				&module,
				&info,
				&opts,
				&msl::PipelineOptions {
					entry_point,
					..Default::default()
				},
			)
			.map_err(|e| e.to_string())?;
			let entry = meta
				.entry_point_names
				.into_iter()
				.next()
				.ok_or("missing Metal entry")?
				.map_err(|e| e.to_string())?;
			(entry, text.into_bytes())
		}
		Target::Dx12 => {
			let mut text = String::new();
			let meta = hlsl::Writer::new(&mut text, &dx, &hlsl::PipelineOptions { entry_point })
				.write(&module, &info, None)
				.map_err(|e| e.to_string())?;
			let entry = meta
				.entry_point_names
				.into_iter()
				.next()
				.ok_or("missing HLSL entry")?
				.map_err(|e| e.to_string())?;
			(entry, text.into_bytes())
		}
	};
	Ok(Artifact {
		entry,
		code,
		workgroup: ep.workgroup_size,
		bindings,
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	const BRIDGE: &str = include_str!("../shaders/bridge.wgsl");
	const MAIN: &str = include_str!("../shaders/composite.wgsl");
	#[test]
	fn production_shaders() {
		for (source, entry, slots) in [
			(MAIN, "main", &[0, 1, 2, 3][..]),
			(BRIDGE, "pack", &[0, 1]),
			(BRIDGE, "unpack", &[0, 2]),
		] {
			for target in [Target::Vulkan, Target::Metal, Target::Dx12] {
				let a = compile(source, entry, target).unwrap();
				assert_eq!(a.workgroup, [8, 8, 1]);
				assert_eq!(a.bindings.iter().map(|b| b.0).collect::<Vec<_>>(), slots);
				match target {
					Target::Vulkan => assert!(a.code.starts_with(&0x07230203u32.to_le_bytes())),
					_ => assert!(String::from_utf8(a.code)
						.unwrap()
						.contains(&format!("{}(", a.entry))),
				}
			}
		}
	}
	#[test]
	fn reject_invalid_inputs() {
		assert!(compile("no", "main", Target::Metal).is_err());
		assert!(compile(BRIDGE, "main", Target::Vulkan).is_err());
	}
}
