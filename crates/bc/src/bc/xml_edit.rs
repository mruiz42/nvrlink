//! Change single values in an XML text and leave every other byte alone (nvrlink patch).
//!
//! A settings write sends a whole section back to the camera. The typed structs in
//! [`super::xml`] drop the fields they don't know, so writing one of them back loses
//! whatever that camera's firmware added. Here the camera's own text is kept instead.
//!
//! A path names elements from below the root, `LedState/state`. Where an element repeats,
//! `[n]` picks the nth from 0, `List/item[2]/name`; without it the first is meant.

use quick_xml::events::Event;
use quick_xml::Reader;
use std::ops::Range;

/// Why a value could not be read or changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
	/// The camera's XML has no such element. It is never added: a camera that doesn't
	/// report a setting doesn't have it.
	#[error("the device has no setting {0}")]
	Missing(String),
	/// The element holds other elements, not a value
	#[error("{0} is a group of settings, not a value")]
	NotAValue(String),
	/// The text is not well-formed XML
	#[error("the device's settings are not valid XML")]
	Malformed,
}

/// Where an element is in the text.
struct Found {
	/// From `<name` to the end of `</name>`
	outer: Range<usize>,
	/// What is between the tags. None for `<name/>`.
	inner: Option<Range<usize>>,
	/// It has elements inside
	group: bool,
}

fn parse_path(path: &str) -> Vec<(&str, usize)> {
	path.split('/')
		.map(|step| {
			step.strip_suffix(']')
				.and_then(|s| s.split_once('['))
				.and_then(|(name, n)| Some((name, n.parse().ok()?)))
				.unwrap_or((step, 0))
		})
		.collect()
}

fn find(xml: &str, path: &str) -> Result<Found, EditError> {
	let steps = parse_path(path);
	let mut reader = Reader::from_str(xml);
	// Elements open now, and how many steps of the path they match. The root matches none.
	let mut depth = 0usize;
	let mut matched = 0usize;
	// How many elements with the name of step `matched` were seen in the matched parent.
	let mut seen = 0usize;
	let mut target: Option<(usize, usize, bool)> = None;
	loop {
		let before = reader.buffer_position() as usize;
		let event = reader.read_event().map_err(|_| EditError::Malformed)?;
		let after = reader.buffer_position() as usize;
		match event {
			Event::Start(ref e) | Event::Empty(ref e) => {
				let empty = matches!(event, Event::Empty(_));
				if let Some(t) = &mut target {
					t.2 = true;
				} else if depth == matched + 1 && e.name().as_ref() == steps[matched].0 {
					if seen == steps[matched].1 {
						let last = matched + 1 == steps.len();
						if last && empty {
							return Ok(Found {
								outer: before..after,
								inner: None,
								group: false,
							});
						}
						if last {
							target = Some((before, after, false));
						}
						if !empty {
							matched += 1;
							seen = 0;
						} else {
							// The parent the path goes through has nothing inside.
							return Err(EditError::Missing(path.to_owned()));
						}
					} else {
						seen += 1;
					}
				}
				if !empty {
					depth += 1;
				}
			}
			Event::End(_) => {
				depth = depth.checked_sub(1).ok_or(EditError::Malformed)?;
				if depth == matched && matched > 0 {
					return match target {
						Some((start, inner, group)) => Ok(Found {
							outer: start..after,
							inner: Some(inner..before),
							group,
						}),
						// A matched parent ended without the rest of the path.
						None => Err(EditError::Missing(path.to_owned())),
					};
				}
			}
			Event::Eof => return Err(EditError::Missing(path.to_owned())),
			_ => {}
		}
	}
}

/// The value at `path`, without the spaces around it. None when there is no such element
/// or it holds other elements.
pub fn get(xml: &str, path: &str) -> Option<String> {
	let found = find(xml, path).ok().filter(|f| !f.group)?;
	let text = found.inner.map_or("", |r| &xml[r]);
	let text = quick_xml::escape::unescape(text).ok()?;
	Some(text.trim().to_owned())
}

/// How many elements the last step of `path` names (its own `[n]` is ignored).
pub fn count(xml: &str, path: &str) -> usize {
	let base = match (path.ends_with(']'), path.rfind('[')) {
		(true, Some(i)) => &path[..i],
		_ => path,
	};
	(0..)
		.take_while(|n| find(xml, &format!("{base}[{n}]")).is_ok())
		.count()
}

/// `xml` with the value at `path` replaced.
pub fn set(xml: &str, path: &str, value: &str) -> Result<String, EditError> {
	let found = find(xml, path)?;
	if found.group {
		return Err(EditError::NotAValue(path.to_owned()));
	}
	let value = quick_xml::escape::escape(value);
	Ok(match found.inner {
		Some(r) => format!("{}{value}{}", &xml[..r.start], &xml[r.end..]),
		None => {
			// `<name attr="x"/>` becomes `<name attr="x">value</name>`.
			let tag = &xml[found.outer.clone()];
			let open = tag.trim_end_matches('>').trim_end_matches('/').trim_end();
			let name = open[1..]
				.split(|c: char| c.is_whitespace())
				.next()
				.unwrap_or_default();
			format!(
				"{}{open}>{value}</{name}>{}",
				&xml[..found.outer.start],
				&xml[found.outer.end..]
			)
		}
	})
}

/// `xml` without the element at `path`, for the few values a camera reports but refuses
/// to get back.
pub fn remove(xml: &str, path: &str) -> Result<String, EditError> {
	let r = find(xml, path)?.outer;
	Ok(format!("{}{}", &xml[..r.start], &xml[r.end..]))
}

#[cfg(test)]
mod tests {
	use super::*;

	const LED: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<body>\n\
		<LedState version=\"1.1\">\n<channelId>2</channelId>\n<ledVersion>2</ledVersion>\n\
		<state>auto</state>\n<newThing a='1'>  7 </newThing>\n<IRLedBrightness>\n\
		<cur>100</cur>\n</IRLedBrightness>\n<doorbell/>\n</LedState>\n</body>\n";

	#[test]
	fn a_value_is_read_by_its_path() {
		assert_eq!(get(LED, "LedState/state").as_deref(), Some("auto"));
		assert_eq!(get(LED, "LedState/newThing").as_deref(), Some("7"));
		assert_eq!(
			get(LED, "LedState/IRLedBrightness/cur").as_deref(),
			Some("100")
		);
		assert_eq!(get(LED, "LedState/doorbell").as_deref(), Some(""));
		// Not at this level, not there at all, or not a value.
		for path in ["state", "LedState/cur", "LedState/nope", "LedState", "LedState/doorbell/x"] {
			assert_eq!(get(LED, path), None, "{path}");
		}
	}

	#[test]
	fn only_the_named_value_changes() {
		let new = set(LED, "LedState/state", "close").unwrap();
		assert_eq!(new, LED.replace(">auto<", ">close<"));
		let back = set(&new, "LedState/state", "auto").unwrap();
		assert_eq!(back, LED);
		let new = set(LED, "LedState/IRLedBrightness/cur", "40").unwrap();
		assert_eq!(new, LED.replace(">100<", ">40<"));
		let new = set(LED, "LedState/doorbell", "on").unwrap();
		assert_eq!(new, LED.replace("<doorbell/>", "<doorbell>on</doorbell>"));
	}

	#[test]
	fn a_missing_setting_is_an_error_and_never_added() {
		assert_eq!(
			set(LED, "LedState/siren", "1"),
			Err(EditError::Missing("LedState/siren".into()))
		);
		assert_eq!(
			set(LED, "LedState/IRLedBrightness", "1"),
			Err(EditError::NotAValue("LedState/IRLedBrightness".into()))
		);
		assert_eq!(set("<body><a></b>", "a", "1"), Err(EditError::Malformed));
	}

	#[test]
	fn repeated_elements_are_picked_by_number() {
		let xml = "<body><L><i><n>a</n></i><x/><i><n>b</n><n>c</n></i></L></body>";
		assert_eq!(count(xml, "L/i"), 2);
		assert_eq!(count(xml, "L/i[1]/n"), 2);
		assert_eq!(count(xml, "L/zz"), 0);
		assert_eq!(get(xml, "L/i[1]/n[1]").as_deref(), Some("c"));
		assert_eq!(get(xml, "L/i[2]/n"), None);
		assert_eq!(
			set(xml, "L/i[1]/n", "z").unwrap(),
			xml.replace(">b<", ">z<")
		);
	}

	#[test]
	fn special_characters_survive() {
		let xml = "<body><Osd><name>Bed &amp; bath</name></Osd></body>";
		assert_eq!(get(xml, "Osd/name").as_deref(), Some("Bed & bath"));
		let new = set(xml, "Osd/name", "<A> & \"é\"").unwrap();
		assert_eq!(get(&new, "Osd/name").as_deref(), Some("<A> & \"é\""));
		assert!(!new.contains("<A>"));
	}

	#[test]
	fn an_element_can_be_left_out() {
		let new = remove(LED, "LedState/ledVersion").unwrap();
		assert_eq!(new, LED.replace("<ledVersion>2</ledVersion>", ""));
	}
}
