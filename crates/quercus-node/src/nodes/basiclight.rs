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

//! Scene-linear tonal adjustments. Control values are neutral at zero.
//! Exposure is measured in stops. The other six controls are signed percentages.
use crate::factory::NodeMeta;
use crate::input;
use crate::jobs::{Job, ShaderJobPayload};
use crate::node::{Category, NodeBehavior, NodeCore};
use crate::value::{NodeValue, NodeValueRow, NodeValueTable, ValueType};

const TYPE: &str = "org.olivevideoeditor.Olive.basiclight";
const CONTROLS: [(&str, &str, f64); 7] = [
	("brightness_in", "Brightness", 100.),
	("contrast_in", "Contrast", 100.),
	("exposure_in", "Exposure (EV)", 16.),
	("shadows_in", "Shadows", 100.),
	("highlights_in", "Highlights", 100.),
	("whites_in", "Whites", 100.),
	("blacks_in", "Blacks", 100.),
];

// ACEScg AP1 luminance, with smooth crossovers on either side of middle gray.
// Only the masks are bounded. Negative and super-white RGB remain representable.
const FRAGMENT: &str = r#"
uniform sampler2D tex_in;
uniform float brightness_in;
uniform float contrast_in;
uniform float exposure_in;
uniform float shadows_in;
uniform float highlights_in;
uniform float whites_in;
uniform float blacks_in;
in vec2 ove_texcoord;
out vec4 frag_color;
void main() {
    vec4 c = texture(tex_in, ove_texcoord);
    vec3 rgb = c.rgb * exp2(exposure_in);
    float y = dot(rgb, vec3(0.27222872, 0.67408177, 0.05368951));
    float dark = 1.0 - smoothstep(0.0, 0.18, y);
    float bright = smoothstep(0.18, 1.0, y);
    float toe = 1.0 - smoothstep(0.0, 0.06, y);
    float shoulder = smoothstep(0.65, 1.0, y);
    float stops = 0.01 * (shadows_in * dark + highlights_in * bright + whites_in * shoulder);
    rgb *= exp2(stops);
    rgb += (rgb - vec3(0.18)) * (contrast_in * 0.01);
    rgb += vec3(0.0018 * brightness_in + 0.0004 * blacks_in * toe);
    frag_color = vec4(rgb, c.a);
}
"#;

struct BasicLight;
impl NodeBehavior for BasicLight {
	fn name(&self) -> &str {
		"Basic Light"
	}
	fn type_id(&self) -> &str {
		TYPE
	}
	fn categories(&self) -> &[Category] {
		&[Category::Color]
	}
	fn description(&self) -> &str {
		"Adjust exposure, contrast and tonal ranges in scene-linear light."
	}
	fn input_name<'a>(&self, id: &'a str) -> &'a str {
		if id == "tex_in" {
			return "Input";
		}
		CONTROLS
			.iter()
			.find(|p| p.0 == id)
			.map(|p| p.1)
			.unwrap_or(id)
	}
	fn value(
		&self,
		core: &NodeCore,
		inputs: &NodeValueRow,
		time: quercus_core::Rational,
		table: &mut NodeValueTable,
	) {
		if !matches!(inputs.get("tex_in"), Some(NodeValue::Texture(_))) {
			return;
		}
		let mut params = inputs.clone();
		for (id, _, limit) in CONTROLS {
			let value = inputs
				.get(id)
				.cloned()
				.unwrap_or_else(|| core.value_at_time(id, -1, time))
				.to_double();
			params.insert(id.into(), NodeValue::Float(value.clamp(-limit, limit)));
		}
		table.push(
			ValueType::Texture,
			NodeValue::Texture(crate::handle::make_owned(Job::ShaderJob(
				ShaderJobPayload {
					node_id: crate::id::NodeId::INVALID,
					time,
					iterations: 1,
					type_id: TYPE.into(),
					shader_id: String::new(),
					effect_input: core.effect_input.clone(),
					params,
					iterative_input: String::new(),
				},
			))),
			None,
		);
	}
	fn shader_code(&self, _: &str) -> Option<String> {
		Some(FRAGMENT.into())
	}
	fn duplicate(&self, _: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(Self))
	}
}

fn create() -> (NodeCore, Box<dyn NodeBehavior>) {
	let mut core = NodeCore::new();
	let mut tex = input::Input::new("tex_in", ValueType::Texture, NodeValue::None);
	tex.flags |= input::flags::NOT_KEYFRAMABLE;
	core.add_input(tex);
	core.flags |= crate::node::flags::VIDEO_EFFECT;
	core.effect_input = "tex_in".into();
	for (id, _, limit) in CONTROLS {
		let mut control = input::Input::new(id, ValueType::Float, NodeValue::Float(0.));
		control.properties = vec![
			("min".into(), NodeValue::Float(-limit)),
			("max".into(), NodeValue::Float(limit)),
		];
		core.add_input(control);
	}
	(core, Box::new(BasicLight))
}

pub(super) fn register(meta: &mut Vec<NodeMeta>) {
	meta.push(NodeMeta {
		type_id: TYPE,
		name: "Basic Light",
		categories: &[Category::Color],
		create,
	});
}
