// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! Transition node: blends the two textures a timeline transition block
//! sits between, driven by a `progress_in` factor.
//!
//! One behavior carries the timeline transition styles
//! ([`TYPE_NAMES`]); the `type_in` combo picks the fragment shader
//! through its shader id ([`SHADER_IDS`]) — the same
//! `node->get_shader_code(shader_id)` dispatch the math nodes use. The
//! two texture inputs are named `tex_in` ("from", the clip before the
//! cut) and `blend_in` ("to", the clip after it), matching the timeline
//! transition block's `out_block_in`/`in_block_in` wiring; `progress_in`
//! is the block's position across its own span, `0.0` at the cut's
//! outgoing side and `1.0` at its incoming side.
//!
//! Like [`crate::nodes::dissolve`], the node never sets a
//! `core.effect_input`: the both-present case boxes one
//! [`ShaderJobPayload`] whose param row carries both textures, and the
//! renderer binds `tex_in`/`blend_in` by name.

use crate::factory::NodeMeta;
use crate::jobs::{Job, ShaderJobPayload};
use crate::node::{Category, NodeBehavior, NodeCore};

/// Outgoing ("from") texture input id. Type: texture; flags:
/// not-keyframable.
pub const TEXTURE_INPUT: &str = "tex_in";

/// Incoming ("to") texture input id. Type: texture; flags:
/// not-keyframable.
pub const BLEND_INPUT: &str = "blend_in";

/// Transition progress input id. Type: float; default `0.0`;
/// properties: `min = 0.0`, `max = 1.0`, `view = percentage`. `0.0`
/// yields `tex_in`, `1.0` yields `blend_in`.
pub const PROGRESS_INPUT: &str = "progress_in";

/// Transition style input id (the combo the block and the inspector
/// both edit). Type: combo; flags: not-connectable, not-keyframable;
/// properties: `combobox_strings` = [`TYPE_NAMES`].
pub const TYPE_INPUT: &str = "type_in";

/// Localized style names, in combo-index order.
pub const TYPE_NAMES: [&str; 8] = [
	"Cross Dissolve",
	"Fade",
	"Wipe",
	"Slide",
	"Dip to White",
	"Iris",
	"Push",
	"Zoom",
];

/// Shader ids for [`TYPE_NAMES`], by combo index. These are the strings
/// the timeline transition block stores so the composite driver can ask
/// the factory for the matching fragment source without instantiating
/// this node in the project graph.
pub const SHADER_IDS: [&str; 8] = [
	"crossdissolve",
	"fade",
	"wipe",
	"slide",
	"diptowhite",
	"iris",
	"push",
	"zoom",
];

/// The shader id for a combo index, clamped to the supported range.
pub fn shader_id_for(index: i64) -> &'static str {
	SHADER_IDS[index.clamp(0, SHADER_IDS.len() as i64 - 1) as usize]
}

/// Cross dissolve: a straight mix, `50/50` at the midpoint.
const SHADER_CROSSDISSOLVE: &str = r#"uniform sampler2D tex_in;
uniform sampler2D blend_in;
uniform bool tex_in_enabled;
uniform bool blend_in_enabled;
uniform float progress_in;

in vec2 ove_texcoord;
out vec4 frag_color;

void main(void) {
    if (!tex_in_enabled && !blend_in_enabled) {
        frag_color = vec4(0.0);
        return;
    }

    if (!tex_in_enabled) {
        frag_color = texture(blend_in, ove_texcoord);
        return;
    }

    if (!blend_in_enabled) {
        frag_color = texture(tex_in, ove_texcoord);
        return;
    }

    vec4 tex_col = texture(tex_in, ove_texcoord);
    vec4 blend_col = texture(blend_in, ove_texcoord);

    frag_color = mix(tex_col, blend_col, progress_in);
}
"#;

// Single-sided Fade keeps straight RGB intact. The stack compositor applies
// coverage once, including any existing key/mask on this clip.
const SHADER_EDGE_FADE: &str = r#"uniform sampler2D tex_in;
uniform float progress_in;
in vec2 ove_texcoord;
out vec4 frag_color;

void main(void) {
    vec4 c = texture(tex_in, ove_texcoord);
    frag_color = vec4(c.rgb, c.a * progress_in);
}
"#;

/// Fade: a dip through the fade color (black), outgoing image down over
/// the first half, incoming image up over the second — the classic
/// "fade to color" cut. The other end of the dip (white) is not exposed
/// yet: W5 exposes no fade-color parameter.
const SHADER_FADE: &str = r#"uniform sampler2D tex_in;
uniform sampler2D blend_in;
uniform bool tex_in_enabled;
uniform bool blend_in_enabled;
uniform float progress_in;

in vec2 ove_texcoord;
out vec4 frag_color;

void main(void) {
    if (!tex_in_enabled && !blend_in_enabled) {
        frag_color = vec4(0.0);
        return;
    }

    if (!tex_in_enabled) {
        frag_color = texture(blend_in, ove_texcoord);
        return;
    }

    if (!blend_in_enabled) {
        frag_color = texture(tex_in, ove_texcoord);
        return;
    }

    vec4 tex_col = texture(tex_in, ove_texcoord);
    vec4 blend_col = texture(blend_in, ove_texcoord);
    vec4 fade_col = vec4(0.0, 0.0, 0.0, 1.0);

    if (progress_in < 0.5) {
        frag_color = mix(tex_col, fade_col, progress_in * 2.0);
    } else {
        frag_color = mix(fade_col, blend_col, (progress_in - 0.5) * 2.0);
    }
}
"#;

/// Wipe: a soft-edged boundary sweeps left to right, the incoming image
/// following behind it.
const SHADER_WIPE: &str = r#"uniform sampler2D tex_in;
uniform sampler2D blend_in;
uniform bool tex_in_enabled;
uniform bool blend_in_enabled;
uniform float progress_in;

in vec2 ove_texcoord;
out vec4 frag_color;

void main(void) {
    if (!tex_in_enabled && !blend_in_enabled) {
        frag_color = vec4(0.0);
        return;
    }

    if (!tex_in_enabled) {
        frag_color = texture(blend_in, ove_texcoord);
        return;
    }

    if (!blend_in_enabled) {
        frag_color = texture(tex_in, ove_texcoord);
        return;
    }

    vec4 tex_col = texture(tex_in, ove_texcoord);
    vec4 blend_col = texture(blend_in, ove_texcoord);

    float soft = 0.02;
    float boundary = progress_in;
    float mask = smoothstep(boundary - soft, boundary + soft, ove_texcoord.x);

    frag_color = mix(blend_col, tex_col, mask);
}
"#;

/// Slide: the outgoing image is pushed off to the left while the
/// incoming image slides in from the right (the C++ "push" direction).
const SHADER_SLIDE: &str = r#"uniform sampler2D tex_in;
uniform sampler2D blend_in;
uniform bool tex_in_enabled;
uniform bool blend_in_enabled;
uniform float progress_in;

in vec2 ove_texcoord;
out vec4 frag_color;

void main(void) {
    if (!tex_in_enabled && !blend_in_enabled) {
        frag_color = vec4(0.0);
        return;
    }

    if (!tex_in_enabled) {
        frag_color = texture(blend_in, ove_texcoord);
        return;
    }

    if (!blend_in_enabled) {
        frag_color = texture(tex_in, ove_texcoord);
        return;
    }

    vec2 from_uv = ove_texcoord + vec2(progress_in, 0.0);
    vec2 to_uv = ove_texcoord - vec2(1.0 - progress_in, 0.0);

    vec4 tex_col = texture(tex_in, from_uv);
    vec4 blend_col = texture(blend_in, to_uv);

    if (ove_texcoord.x < 1.0 - progress_in) {
        frag_color = tex_col;
    } else {
        frag_color = blend_col;
    }
}
"#;

// Operate directly on premultiplied, scene-linear ACEScg. Never clamp
// scene RGB: float images routinely contain negative and over-white values.
macro_rules! transition_shader {
	($body:literal) => {
		concat!(
			r#"uniform sampler2D tex_in;
uniform sampler2D blend_in;
uniform bool tex_in_enabled;
uniform bool blend_in_enabled;
uniform float progress_in;
uniform vec2 resolution_in;

in vec2 ove_texcoord;
out vec4 frag_color;

void main(void) {
    vec2 uv = ove_texcoord;
    float t = clamp(progress_in, 0.0, 1.0);
    vec4 a = tex_in_enabled ? texture(tex_in, uv) : vec4(0.0);
    vec4 b = blend_in_enabled ? texture(blend_in, uv) : vec4(0.0);
    if (t <= 0.0 || !blend_in_enabled) {
        frag_color = a;
        return;
    }
    if (t >= 1.0 || !tex_in_enabled) {
        frag_color = b;
        return;
    }
"#,
			$body,
			"\n}\n"
		)
	};
}

// White is the neutral ACEScg triplet at reference white, not display code white.
const SHADER_DIP_TO_WHITE: &str = transition_shader!(
	r#"
    frag_color = t < 0.5 ? mix(a, vec4(1.0), 2.0 * t)
                         : mix(vec4(1.0), b, 2.0 * t - 1.0);
"#
);

// A circular aperture measured in pixels keeps its shape on non-square rasters.
const SHADER_IRIS: &str = transition_shader!(
	r#"
    vec2 size_px = max(resolution_in, vec2(1.0));
    float radius = length(size_px) * 0.5 * t;
    float distance_px = length((uv - vec2(0.5)) * size_px);
    frag_color = mix(b, a, smoothstep(radius - 0.75, radius + 0.75, distance_px));
"#
);

// Push vertically so existing horizontal Slide projects retain their direction.
const SHADER_PUSH: &str = transition_shader!(
	r#"
    float y = uv.y + t;
    frag_color = y < 1.0 ? texture(tex_in, vec2(uv.x, y))
                         : texture(blend_in, vec2(uv.x, y - 1.0));
"#
);

// Zoom into the outgoing centre as the incoming shot settles at native scale.
const SHADER_ZOOM: &str = transition_shader!(
	r#"
    vec2 offset_uv = uv - vec2(0.5);
    float weight = smoothstep(0.0, 1.0, t);
    vec4 outgoing = texture(tex_in, vec2(0.5) + offset_uv / (1.0 + t));
    vec4 incoming = texture(blend_in, vec2(0.5) + offset_uv / (2.0 - t));
    frag_color = mix(outgoing, incoming, weight);
"#
);

/// Transition node. Unit-like: the style rides in `type_in`, so there is
/// no per-instance state.
pub struct TransitionNode;

impl TransitionNode {
	/// The fragment source for a shader id; an unknown id falls back to
	/// cross dissolve (the only style the timeline creates by default).
	fn shader_frag(shader_id: &str) -> &'static str {
		match shader_id {
			"fade" => SHADER_FADE,
			"edgefade" => SHADER_EDGE_FADE,
			"wipe" => SHADER_WIPE,
			"slide" => SHADER_SLIDE,
			"diptowhite" => SHADER_DIP_TO_WHITE,
			"iris" => SHADER_IRIS,
			"push" => SHADER_PUSH,
			"zoom" => SHADER_ZOOM,
			_ => SHADER_CROSSDISSOLVE,
		}
	}
}

impl NodeBehavior for TransitionNode {
	/// Human-readable name.
	fn name(&self) -> &str {
		"Transition"
	}

	/// Stable type id.
	fn type_id(&self) -> &str {
		"org.olivevideoeditor.Olive.transition"
	}

	/// Categories. Filed under timeline (the `Category` enum has no
	/// transition group; the transition *block* sits in the same one).
	fn categories(&self) -> &[Category] {
		&[Category::Timeline]
	}

	/// Description.
	fn description(&self) -> &str {
		"Blend the two sides of a cut with a transition style."
	}

	/// Localized input names: `tex_in` -> "From", `blend_in` -> "To",
	/// `progress_in` -> "Progress", `type_in` -> "Type" (the ids the
	/// transition block's `out_block_in`/`in_block_in` display names
	/// mirror).
	fn input_name<'a>(&self, id: &'a str) -> &'a str {
		match id {
			TEXTURE_INPUT => "From",
			BLEND_INPUT => "To",
			PROGRESS_INPUT => "Progress",
			TYPE_INPUT => "Type",
			_ => id,
		}
	}

	/// Evaluate outputs: if only one texture is present, push it as-is
	/// (a transition against nothing is the input itself); if both are
	/// present, push one shader job over the whole input row; if
	/// neither, push nothing.
	///
	/// The resolved progress and the shader id the `type_in` combo
	/// selects are written into the job row, so the `progress_in`
	/// uniform is always present (the composite driver relies on that,
	/// and `run_effect`'s row is otherwise only as complete as the
	/// caller's).
	fn value(
		&self,
		core: &NodeCore,
		inputs: &crate::value::NodeValueRow,
		time: quercus_core::Rational,
		table: &mut crate::value::NodeValueTable,
	) {
		use crate::value::{NodeValue, ValueType};

		let tex = inputs.get(TEXTURE_INPUT);
		let blend = inputs.get(BLEND_INPUT);

		match (tex, blend) {
			(Some(NodeValue::Texture(_)), Some(NodeValue::Texture(_))) => {
				let progress = match inputs.get(PROGRESS_INPUT) {
					Some(v) => v.to_double(),
					None => core.value_at_time(PROGRESS_INPUT, -1, time).to_double(),
				};
				let ty = match inputs.get(TYPE_INPUT) {
					Some(v) => v.to_double() as i64,
					None => core.value_at_time(TYPE_INPUT, -1, time).to_double() as i64,
				};

				let mut params = inputs.clone();
				params.insert(PROGRESS_INPUT.to_string(), NodeValue::Float(progress));
				params.insert(TYPE_INPUT.to_string(), NodeValue::Combo(ty));

				table.push(
					ValueType::Texture,
					NodeValue::Texture(crate::handle::make_owned(Job::ShaderJob(
						ShaderJobPayload {
							node_id: crate::id::NodeId::INVALID,
							time,
							iterations: 1,
							type_id: self.type_id().to_string(),
							shader_id: shader_id_for(ty).to_string(),
							effect_input: core.effect_input.clone(),
							params,
							iterative_input: String::new(),
						},
					))),
					None,
				);
			}
			(Some(t @ NodeValue::Texture(_)), _) => {
				table.push(ValueType::Texture, t.clone(), None);
			}
			(_, Some(b @ NodeValue::Texture(_))) => {
				table.push(ValueType::Texture, b.clone(), None);
			}
			_ => {}
		}
	}

	/// Shader code request: the fragment source for the requested style
	/// id (see [`SHADER_IDS`]).
	fn shader_code(&self, request: &str) -> Option<String> {
		Some(Self::shader_frag(request).to_string())
	}

	/// Deep copy.
	fn duplicate(&self, _core: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(TransitionNode))
	}
}

/// Constructor: adds `tex_in`, `blend_in`, `progress_in` and `type_in`
/// with the defaults and properties documented on the constants and sets
/// the video-effect flag (no effect input: both textures bind by name).
pub fn create() -> (NodeCore, Box<dyn NodeBehavior>) {
	let mut core = NodeCore::new();

	let mut tex = crate::input::Input::new(
		TEXTURE_INPUT,
		crate::value::ValueType::Texture,
		crate::value::NodeValue::None,
	);
	tex.flags |= crate::input::flags::NOT_KEYFRAMABLE;
	core.add_input(tex);

	let mut blend = crate::input::Input::new(
		BLEND_INPUT,
		crate::value::ValueType::Texture,
		crate::value::NodeValue::None,
	);
	blend.flags |= crate::input::flags::NOT_KEYFRAMABLE;
	core.add_input(blend);

	let mut progress = crate::input::Input::new(
		PROGRESS_INPUT,
		crate::value::ValueType::Float,
		crate::value::NodeValue::Float(0.0),
	);
	progress.properties = vec![
		("min".to_string(), crate::value::NodeValue::Float(0.0)),
		("max".to_string(), crate::value::NodeValue::Float(1.0)),
		(
			"view".to_string(),
			crate::value::NodeValue::Text("percentage".into()),
		),
	];
	core.add_input(progress);

	let mut ty = crate::input::Input::new(
		TYPE_INPUT,
		crate::value::ValueType::Combo,
		crate::value::NodeValue::Combo(0),
	);
	ty.flags |= crate::input::flags::NOT_CONNECTABLE | crate::input::flags::NOT_KEYFRAMABLE;
	ty.properties = vec![(
		"combobox_strings".to_string(),
		crate::value::NodeValue::Binary(TYPE_NAMES.join(",").into_bytes()),
	)];
	core.add_input(ty);

	core.flags |= crate::node::flags::VIDEO_EFFECT;

	(core, Box::new(TransitionNode))
}

/// Adds the timeline transition node to the node factory table.
///
/// `meta` is the vector `register_all` collects and hands to the factory; the new
/// entry registers type id `org.olivevideoeditor.Olive.transition`, display name
/// "Transition", the Timeline category, and the `create` constructor. This is
/// the generic cross-fade block that timeline transitions instantiate; the id
/// must match `TransitionNode::type_id` so serialized transitions resolve back to
/// it.
pub fn register(meta: &mut Vec<NodeMeta>) {
	meta.push(NodeMeta {
		type_id: "org.olivevideoeditor.Olive.transition",
		name: "Transition",
		categories: &[Category::Timeline],
		create,
	});
}

#[cfg(test)]
mod tests;
