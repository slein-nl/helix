use cosmic_text::{
    fontdb, Attrs, Family, FeatureTag, FontFeatures, FontSystem, Stretch, Style, Weight,
};
use helix_term::config::GuiConfig;

pub struct Font {
    family: Option<String>,
    weight: Weight,
    style: Style,
    stretch: Stretch,
    face: Option<fontdb::ID>,
    features: FontFeatures,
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
        Self {
            family: selected.and_then(|face| face.families.first().map(|(name, _)| name.clone())),
            weight: selected.map_or(Weight::NORMAL, |face| face.weight),
            style: selected.map_or(Style::Normal, |face| face.style),
            stretch: selected.map_or(Stretch::Normal, |face| face.stretch),
            face: face.map(|face| face.id),
            features,
        }
    }

    pub fn attrs(&self, bold: bool, italic: bool) -> Attrs<'_> {
        Attrs::new()
            .family(
                self.family
                    .as_deref()
                    .map_or(Family::Monospace, Family::Name),
            )
            .weight(if bold {
                self.weight.max(Weight::BOLD)
            } else {
                self.weight
            })
            .style(if italic { Style::Italic } else { self.style })
            .stretch(self.stretch)
            .font_features(self.features.clone())
    }

    pub fn line_height(&self, fonts: &mut FontSystem, size: f32) -> Option<f32> {
        let font = fonts.get_font(self.face?)?;
        let metrics = font.as_swash().metrics(&[]).scale(size);
        let height = metrics.ascent + metrics.descent + metrics.leading.max(0.);
        (height.is_finite() && height >= 1.).then_some(height.ceil())
    }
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
