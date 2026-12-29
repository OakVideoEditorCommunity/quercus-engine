//! Common pixel-depth policy for descriptor, preferences and CPU/CUDA images.
use crate::{
	error::Error,
	image::BitDepth,
	property::{PropertySet, Value},
};

pub(crate) const SUPPORTED: &str = "OfxImageEffectPropSupportedPixelDepths";
pub(crate) const MULTIPLE: &str = "OfxImageEffectPropMultipleClipDepths";
pub(crate) const LEGACY: &str = "OfxImageEffectPropSupportsMultipleClipDepths";
pub(crate) const DEPTHS: [BitDepth; 4] = [
	BitDepth::Float,
	BitDepth::Half,
	BitDepth::Short,
	BitDepth::Byte,
];

pub(crate) fn supported(props: &PropertySet, d: BitDepth) -> bool {
	// Some older plugins omit this list and negotiate only via preferences.
	let n = props.dimension(SUPPORTED);
	n==0 || (0..n).any(|i|matches!(props.get(SUPPORTED,i),Some(Value::String(s)) if s.as_bytes()==d.to_ofx().as_bytes()))
}

pub(crate) fn preferred(props: &PropertySet) -> Option<BitDepth> {
	DEPTHS.into_iter().find(|d| supported(props, *d))
}

pub(crate) fn requested(
	props: &PropertySet,
	out: &PropertySet,
	name: &str,
	fallback: BitDepth,
) -> Result<BitDepth, Error> {
	let Some(request) = clip_request(props, out, name)? else {
		return Ok(fallback);
	};
	// With no descriptor list the plugin's preference is our only evidence
	// of support. Otherwise keep the highest common precision regardless
	// of declaration order or a lower optional preference.
	if props.dimension(SUPPORTED) == 0 {
		Ok(request)
	} else {
		preferred(props).ok_or(Error::Invalid)
	}
}

// A mixed-depth effect's descriptor lists the union of its clip formats.
// The output's highest supported depth may be invalid for a particular input.
pub(super) fn clip_request(
	props: &PropertySet,
	out: &PropertySet,
	name: &str,
) -> Result<Option<BitDepth>, Error> {
	let Some(Value::String(s)) = out.get(name, 0) else {
		return Ok(None);
	};
	BitDepth::from_ofx(&s.to_string_lossy())
		.filter(|d| supported(props, *d))
		.map(Some)
		.ok_or_else(|| Error::Failed(format!("unsupported depth {s:?} for {name}")))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::ffi::CString;

	const OUTPUT_DEPTH: &str = "OfxImageClipPropDepth";

	fn string(value: &str) -> Value {
		Value::String(CString::new(value).unwrap())
	}

	fn declared(depths: &[BitDepth]) -> PropertySet {
		let props = PropertySet::new();
		props.define(
			SUPPORTED,
			depths.iter().map(|depth| string(depth.to_ofx())).collect(),
		);
		props
	}

	fn output_preference(depth: &str) -> PropertySet {
		let out = PropertySet::new();
		out.set_one(OUTPUT_DEPTH, string(depth));
		out
	}

	/// Standard OFX pixel depths in decreasing precision: F32 (`Float`),
	/// F16 (`Half`), U16 (`Short`), then U8 (`Byte`).
	#[test]
	fn preferred_uses_precision_order_for_every_scrambled_combination() {
		use BitDepth::{Byte, Float, Half, Short};

		let scrambled = [Short, Float, Byte, Half];
		let precision_order = [Float, Half, Short, Byte];
		for mask in 1..1 << scrambled.len() {
			let declared_depths: Vec<_> = scrambled
				.iter()
				.enumerate()
				.filter(|(index, _)| mask & (1 << index) != 0)
				.map(|(_, depth)| *depth)
				.collect();
			let expected = precision_order
				.into_iter()
				.find(|depth| declared_depths.contains(depth));
			assert_eq!(
				preferred(&declared(&declared_depths)),
				expected,
				"declared depths: {declared_depths:?}"
			);
		}
	}

	#[test]
	fn non_empty_list_without_supported_depth_has_no_preference() {
		let props = PropertySet::new();
		props.define(
			SUPPORTED,
			vec![string("OfxBitDepthNone"), string("VendorBitDepth")],
		);

		assert_eq!(preferred(&props), None);
		assert!(DEPTHS.into_iter().all(|depth| !supported(&props, depth)));
	}

	/// OFX defines no standard U10 pixel-depth tag; an unknown tag is rejected.
	#[test]
	fn unknown_u10_tag_is_not_accepted_as_short() {
		let props = PropertySet::new();
		props.define(
			SUPPORTED,
			vec![string("OfxBitDepthU10"), string("OfxBitDepthShort")],
		);
		let out = output_preference("OfxBitDepthU10");

		assert_eq!(preferred(&props), Some(BitDepth::Short));
		assert!(matches!(
			requested(&props, &out, OUTPUT_DEPTH, BitDepth::Float),
			Err(Error::Failed(_))
		));
	}

	#[test]
	fn omitted_list_allows_all_depths_and_prefers_float() {
		let props = PropertySet::new();

		assert!(DEPTHS.into_iter().all(|depth| supported(&props, depth)));
		assert_eq!(preferred(&props), Some(BitDepth::Float));
	}

	#[test]
	fn mixed_input_is_constrained_by_clip_even_when_output_supports_float() {
		let props = declared(&[BitDepth::Byte, BitDepth::Float]);
		let out = output_preference(BitDepth::Byte.to_ofx());
		assert_eq!(clip_request(&props, &out, OUTPUT_DEPTH).unwrap(), Some(BitDepth::Byte));
		assert_eq!(clip_request(&props, &out, "absent").unwrap(), None);
		let invalid = output_preference(BitDepth::Half.to_ofx());
		assert!(clip_request(&props, &invalid, OUTPUT_DEPTH).is_err());
	}

	#[test]
	fn lower_preference_cannot_reduce_available_precision() {
		use BitDepth::{Byte, Float, Half, Short};
		let out = output_preference(Byte.to_ofx());
		for depths in [
			&[Byte, Short, Float, Half][..],
			&[Byte, Half, Short],
			&[Byte, Short],
			&[Byte],
		] {
			let props = declared(depths);
			assert_eq!(
				requested(&props, &out, OUTPUT_DEPTH, Byte).unwrap(),
				preferred(&props).unwrap()
			);
		}
	}

	#[test]
	fn requested_validates_preferences_and_uses_fallback_when_omitted() {
		let props = declared(&[BitDepth::Byte, BitDepth::Half]);
		let supported_preference = output_preference("OfxBitDepthHalf");
		let undeclared_preference = output_preference("OfxBitDepthFloat");
		let omitted_preference = PropertySet::new();

		assert_eq!(
			requested(&props, &supported_preference, OUTPUT_DEPTH, BitDepth::Byte).unwrap(),
			BitDepth::Half
		);
		assert!(matches!(
			requested(&props, &undeclared_preference, OUTPUT_DEPTH, BitDepth::Byte),
			Err(Error::Failed(_))
		));
		assert_eq!(
			requested(&props, &omitted_preference, OUTPUT_DEPTH, BitDepth::Byte).unwrap(),
			BitDepth::Byte
		);
	}
}
