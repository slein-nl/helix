use cosmic_text::{
    fontdb, Attrs, AttrsOwned, CacheKeyFlags, Family, FeatureTag, FontFeatures, FontSystem,
    Stretch, Style, Weight,
};
use helix_term::config::GuiConfig;

pub struct Font {
    normal: AttrsOwned,
    bold: AttrsOwned,
    italic: AttrsOwned,
    bold_italic: AttrsOwned,
    face: Option<fontdb::ID>,
}

impl Font {
    pub fn resolve(fonts: &FontSystem, config: &GuiConfig) -> Self {
        let db = fonts.db();
        let family = config
            .font_family
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let matched = family.and_then(|name| match_system_font(db, name));
        let fallback =
            if let Some(name) = family.filter(|name| !name.eq_ignore_ascii_case("monospace")) {
                Family::Name(name)
            } else {
                Family::Monospace
            };
        let face = matched.or_else(|| {
            db.query(&fontdb::Query {
                families: &[fallback, Family::Monospace],
                ..Default::default()
            })
            .and_then(|id| db.face(id))
        });

        let mut features = FontFeatures::new();
        for feature in &config.font_features {
            features.set(FeatureTag::new(&feature.tag), feature.value);
        }

        let selected = face.filter(|_| family.is_some());
        if let Some(face) = selected {
            log::debug!("GUI font: {}", face.post_script_name);
        }
        let normal = Attrs::new()
            .family(
                selected
                    .and_then(|face| face.families.first())
                    .map_or(Family::Monospace, |(name, _)| Family::Name(name)),
            )
            .weight(selected.map_or(Weight::NORMAL, |face| face.weight))
            .style(selected.map_or(Style::Normal, |face| face.style))
            .stretch(selected.map_or(Stretch::Normal, |face| face.stretch))
            .font_features(features);
        let bold = normal.clone().weight(normal.weight.max(Weight::BOLD));
        Self {
            normal: AttrsOwned::new(&normal),
            bold: AttrsOwned::new(&bold),
            italic: AttrsOwned::new(&italic_attrs(db, normal)),
            bold_italic: AttrsOwned::new(&italic_attrs(db, bold)),
            face: face.map(|face| face.id),
        }
    }

    pub fn attrs(&self, bold: bool, italic: bool) -> Attrs<'_> {
        match (bold, italic) {
            (false, false) => &self.normal,
            (true, false) => &self.bold,
            (false, true) => &self.italic,
            (true, true) => &self.bold_italic,
        }
        .as_attrs()
    }

    pub fn line_height(&self, fonts: &mut FontSystem, size: f32) -> Option<f32> {
        let font = fonts.get_font(self.face?)?;
        let metrics = font.as_swash().metrics(&[]).scale(size);
        let height = metrics.ascent + metrics.descent + metrics.leading.max(0.);
        (height.is_finite() && height >= 1.).then_some(height.ceil())
    }
}

fn italic_attrs<'a>(db: &fontdb::Database, mut attrs: Attrs<'a>) -> Attrs<'a> {
    // Requesting italic directly from cosmic-text can exclude the upright
    // faces of the chosen family. Resolve the variant within that family
    // first and synthesize the slant when only an upright face is available.
    attrs.style = Style::Italic;
    let face = db
        .query(&fontdb::Query {
            families: &[attrs.family],
            weight: attrs.weight,
            stretch: attrs.stretch,
            style: attrs.style,
        })
        .and_then(|id| db.face(id));
    if let Some(face) = face {
        attrs.weight = face.weight;
        attrs.stretch = face.stretch;
        attrs.style = face.style;
        if face.style == Style::Normal {
            attrs.cache_key_flags.insert(CacheKeyFlags::FAKE_ITALIC);
        }
    }
    attrs
}

#[cfg(target_os = "linux")]
fn match_system_font<'a>(db: &'a fontdb::Database, family: &str) -> Option<&'a fontdb::FaceInfo> {
    use std::{path::Path, process::Command};

    // Match the face as well as its family. Fontconfig aliases can specify a
    // weight, such as SemiBold, even when the user requests just "monospace".
    let output = Command::new("fc-match")
        .args(["-f", "%{file}\n%{index}\n", "--", family])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let output = std::str::from_utf8(&output.stdout).ok()?;
    let mut lines = output.lines();
    let path = Path::new(lines.next()?);
    let index = lines.next()?.parse::<u32>().ok()?;
    db.faces().find(|face| {
        face.index == index
            && match &face.source {
                fontdb::Source::File(file) | fontdb::Source::SharedFile(file, _) => file == path,
                fontdb::Source::Binary(_) => false,
            }
    })
}

#[cfg(not(target_os = "linux"))]
fn match_system_font<'a>(_: &'a fontdb::Database, _: &str) -> Option<&'a fontdb::FaceInfo> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn italic_stays_in_the_configured_family() {
        let mut db = fontdb::Database::new();
        let face = |family: &str, weight, style| fontdb::FaceInfo {
            id: fontdb::ID::dummy(),
            source: fontdb::Source::Binary(Arc::new(Vec::<u8>::new())),
            index: 0,
            families: vec![(family.into(), fontdb::Language::English_UnitedStates)],
            post_script_name: family.into(),
            style,
            weight,
            stretch: Stretch::Normal,
            monospaced: true,
        };
        db.push_face_info(face("Primary", Weight::SEMIBOLD, Style::Normal));
        db.push_face_info(face("Primary", Weight::BOLD, Style::Normal));
        db.push_face_info(face("Other", Weight::SEMIBOLD, Style::Italic));

        for weight in [Weight::SEMIBOLD, Weight::BOLD] {
            let attrs = Attrs::new().family(Family::Name("Primary")).weight(weight);
            let italic = italic_attrs(&db, attrs);
            assert_eq!(italic.family, Family::Name("Primary"));
            assert_eq!(italic.weight, weight);
            assert_eq!(italic.style, Style::Normal);
            assert!(italic.cache_key_flags.contains(CacheKeyFlags::FAKE_ITALIC));
        }

        db.push_face_info(face("Primary", Weight::SEMIBOLD, Style::Oblique));
        db.push_face_info(face("Primary", Weight::BOLD, Style::Oblique));
        for weight in [Weight::SEMIBOLD, Weight::BOLD] {
            let attrs = Attrs::new().family(Family::Name("Primary")).weight(weight);
            let italic = italic_attrs(&db, attrs);
            assert_eq!(italic.weight, weight);
            assert_eq!(italic.style, Style::Oblique);
            assert!(!italic.cache_key_flags.contains(CacheKeyFlags::FAKE_ITALIC));
        }
    }
}
