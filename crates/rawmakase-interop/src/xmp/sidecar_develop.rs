//! A photo's Camera Raw develop settings (`crs:`) as its XMP sidecar holds
//! them: what Lightroom Classic, Camera Raw, Bridge and programs that write
//! their format (LRTimelapse, say) leave beside a RAW.
//!
//! The catalog keeps the packet as it was read (its `sidecar_develop`
//! table) and hands it out where it hands out the develop settings of a
//! photo imported from a Lightroom catalog. It is converted when the photo
//! is shown or exported, as those are ([`crate::edits::lightroom_edit`]). So a later release that renders more
//! of Camera Raw's settings renders more of a sidecar read by this one.
use super::apply::METADATA;
use crate::model::recipe::Recipe;
use anyhow::Result;

/// Whether a photo's Adobe develop settings, as the catalog hands them out
/// ([`crate::edits::EditRecord::lightroom`]), are a sidecar's XMP packet, not the
/// table a Lightroom catalog stores (`s = { … }`,
/// [`crate::lr_develop::develop_fields`]). The two can't be mistaken for each
/// other: XML starts with `<`, after a byte order mark at most.
pub fn is_packet(text: &str) -> bool {
    text.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with('<')
}

/// The sidecar packet `text` when it holds develop settings to apply to its
/// photo: any Camera Raw setting besides the ones that only describe the
/// packet. `None` for a sidecar of descriptive metadata alone, for one whose
/// settings are already in the file's pixels (`crs:AlreadyApplied`), and for
/// one that can't be read as settings.
pub fn packet(text: &str) -> Option<&str> {
    let preset = super::parse_photo_settings(text).ok()?;
    let applied = super::boolean(&preset.settings, "AlreadyApplied")
        .ok()
        .flatten()
        == Some(true);
    let settings = !preset.curves.is_empty()
        || !preset.local.is_empty()
        || !preset.look.is_empty()
        || preset
            .settings
            .keys()
            .any(|key| !METADATA.contains(&key.as_str()));
    (settings && !applied).then_some(text)
}

/// A sidecar's develop settings as RAWmakase renders them, from Adobe
/// Default as Camera Raw stores them, with the settings it can't render yet:
/// every stage that fits the photo applies and the rest are reported, as for
/// a photo's Lightroom edit ([`crate::lr_develop::convert_develop`]).
pub fn convert(
    text: &str,
    m: &crate::camera_data::Metadata,
    profiles: &[std::sync::Arc<crate::camera_profiles::CameraProfile>],
) -> Result<(Recipe, Vec<String>)> {
    // Only RAWmakase's own settings name a Lensfun lens, and RAWmakase writes
    // no develop settings to sidecars: converted against no database.
    let none = crate::lens::lensfun::installed::Handle::none();
    let mut preset = super::parse_photo_settings(text)?;
    preset.name = "Imported Lightroom edit".into();
    let mut warnings = Vec::new();
    // A look that isn't available is reported on its own, so the base
    // profile's fallback and every other setting still apply.
    if !preset.look_available(m, profiles) {
        warnings.push(format!(
            "Missing or unsupported enhanced profile ‘{}’ for {}",
            preset.look, m.model
        ));
        preset.look.clear();
        preset.settings.remove("RAWmakaseLookUUID");
        preset.settings.remove(super::look::SETTING);
        preset.settings.remove(super::look::GRAYSCALE);
    }
    let base = Recipe::with_profiles(m, profiles);
    let (recipe, skipped) = preset.apply_lenient(&base, m, profiles, None, &none)?;
    warnings.extend(skipped);
    if let Some((asked, used)) = preset.profile_substitute(m, profiles) {
        warnings.push(format!("{asked} isn't imported; rendered with {used}"));
    }
    warnings.extend(recipe.missing_lens_profile(m));
    warnings.sort();
    warnings.dedup();
    Ok((recipe, warnings))
}

/// What a sidecar's develop settings say without the photo at hand: whether
/// they crop it (`crs:HasCrop`) and whether its Treatment is Black & White
/// (a named look's own `ConvertToGrayscale` when it carries one, else the
/// packet's, as [`crate::lr_develop::grayscale`] reads a Lightroom edit).
/// `None` when the packet can't be read.
pub fn facts(text: &str) -> Option<Facts> {
    let preset = super::parse_photo_settings(text).ok()?;
    let flag = |key: &str| super::boolean(&preset.settings, key).ok().flatten();
    let look = (!preset.look.is_empty())
        .then(|| flag(super::look::GRAYSCALE))
        .flatten();
    Some(Facts {
        cropped: flag("HasCrop") == Some(true),
        grayscale: look.or_else(|| flag("ConvertToGrayscale")) == Some(true),
    })
}

/// [`facts`]' answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub cropped: bool,
    pub grayscale: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera_data::Metadata;

    /// A sidecar as LRTimelapse writes one: Camera Raw settings in attributes,
    /// a gradient mask, and no `photoshop:SidecarForExtension`.
    fn sidecar(attributes: &str, elements: &str) -> String {
        format!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about=""
    xmlns:xmp="http://ns.adobe.com/xap/1.0/"
    xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/"
   xmp:Rating="4"
   {attributes}>
   {elements}
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>"#
        )
    }

    #[test]
    fn stored_text_says_which_format_it_is() {
        assert!(is_packet(&sidecar("crs:Exposure2012=\"+0.50\"", "")));
        assert!(is_packet("\u{feff}<?xpacket begin=\"\"?><x:xmpmeta/>"));
        assert!(!is_packet("s = { Exposure2012 = 0.5 }"));
        assert!(!is_packet(""));
    }

    #[test]
    fn a_sidecar_converts_as_its_photos_settings_without_saying_it_is_one() -> Result<()> {
        // Camera Raw's record of the preset a photo's settings came from is a
        // blocker in a preset file and provenance in a photo's sidecar.
        let text = sidecar(
            r#"crs:ProcessVersion="15.4" crs:Exposure2012="+0.50" crs:HasSettings="True""#,
            r#"<crs:Preset><rdf:Description crs:Name="Vivid"/></crs:Preset>"#,
        );
        assert!(
            crate::xmp::parse(std::path::Path::new("a.xmp"), &text)?
                .blockers
                .iter()
                .any(|b| b.contains("Preset"))
        );
        let (recipe, warnings) = convert(&text, &Metadata::default(), &[])?;
        assert_eq!(recipe.exposure, 0.5);
        assert!(
            !warnings.iter().any(|w| w.contains("Preset")),
            "{warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn only_a_sidecar_with_settings_to_apply_is_kept() {
        let develop = sidecar("crs:Exposure2012=\"+0.50\"", "");
        assert_eq!(packet(&develop), Some(develop.as_str()));
        // Descriptive metadata alone, as RAWmakase and digiKam write it.
        assert_eq!(packet(&sidecar("", "")), None);
        // Settings that only describe the packet.
        let described = sidecar("crs:Version=\"15.4\" crs:RawFileName=\"a.NEF\"", "");
        assert_eq!(packet(&described), None);
        // Settings already rendered into the file's pixels.
        let applied = sidecar("crs:Exposure2012=\"+0.50\" crs:AlreadyApplied=\"True\"", "");
        assert_eq!(packet(&applied), None);
        assert_eq!(packet("not xml"), None);
    }

    #[test]
    fn crop_and_treatment_are_read_without_the_photo() {
        let facts_of = |attributes: &str| facts(&sidecar(attributes, ""));
        assert_eq!(facts_of("crs:Exposure2012=\"0\""), Some(Facts::default()));
        assert_eq!(
            facts_of("crs:HasCrop=\"True\" crs:ConvertToGrayscale=\"True\""),
            Some(Facts {
                cropped: true,
                grayscale: true
            })
        );
        assert_eq!(facts("not xml"), None);
    }
}
