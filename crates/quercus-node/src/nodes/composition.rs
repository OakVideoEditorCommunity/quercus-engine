//! A timed GPU source. Only the stable scene key belongs to the clip.
use crate::{
	factory::NodeMeta,
	input::Input,
	node::{Category, NodeBehavior, NodeCore},
	value::{NodeValue, ValueType},
};

struct Composition;
const TYPE: &str = "org.oakvideoeditor.composition";
impl NodeBehavior for Composition {
	fn name(&self) -> &str {
		"Oak Effects"
	}
	fn type_id(&self) -> &str {
		TYPE
	}
	fn categories(&self) -> &[Category] {
		&[Category::Generator]
	}
	fn duplicate(&self, _: &NodeCore) -> Option<Box<dyn NodeBehavior>> {
		Some(Box::new(Self))
	}
}
pub(super) fn register(meta: &mut Vec<NodeMeta>) {
	meta.push(NodeMeta {
		type_id: TYPE,
		name: "Oak Effects",
		categories: &[Category::Generator],
		create: || {
			let mut core = NodeCore::new();
			core.flags |= crate::node::flags::DONT_SHOW_IN_CREATE_MENU;
			core.add_input(Input::new(
				"scene_id",
				ValueType::Text,
				NodeValue::Text(String::new()),
			));
			(core, Box::new(Composition))
		},
	});
}
