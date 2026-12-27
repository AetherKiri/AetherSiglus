//! Glyph rasterisation for text windows, text objects and `grpTextout`.
//!
//! A [`FontSet`] holds a primary face and fallbacks: a character missing
//! from the primary face (a hanzi in a Chinese translation, a hangul
//! syllable, ...) is drawn from the first fallback that has it.

use std::collections::HashMap;
use std::rc::Rc;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};

/// One glyph as an 8-bit coverage map relative to the pen position on the
/// baseline.
#[derive(Debug, Clone, PartialEq)]
pub struct Glyph {
    pub width: usize,
    pub height: usize,
    pub left: i32,
    pub top: i32,
    pub coverage: Vec<u8>,
    /// Horizontal advance in pixels.
    pub advance: f32,
}

struct Face {
    font: FontVec,
    baseline: f32,
}

pub struct FontSet {
    faces: Vec<Face>,
    primary: usize,
    cache: HashMap<(char, u32, bool), Option<Rc<Glyph>>>,
}

impl std::fmt::Debug for FontSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FontSet({} faces)", self.faces.len())
    }
}

/// Fonts tried in order; the first that loads becomes primary and the
/// others are fallbacks.
const CANDIDATES: &[&str] = &[
    // macOS
    "/System/Library/Fonts/ヒラギノ角ゴシック W4.ttc",
    "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    "/System/Library/Fonts/Supplemental/Osaka.ttf",
    "/Library/Fonts/Arial Unicode.ttf",
    // Windows
    r"C:\Windows\Fonts\msgothic.ttc",
    r"C:\Windows\Fonts\YuGothM.ttc",
    r"C:\Windows\Fonts\meiryo.ttc",
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\mingliub.ttc",
    r"C:\Windows\Fonts\malgun.ttf",
    // Linux / BSD
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/OTF/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/fonts-japanese-gothic.ttf",
    "/usr/share/fonts/truetype/takao-gothic/TakaoGothic.ttf",
    "/usr/share/fonts/ipa-gothic/ipag.ttf",
    "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
    "romfs:/font.ttf",
];

fn load_face(bytes: Vec<u8>) -> Option<Face> {
    // Inspect collection members without copying the whole font per index.
    let (index, face) = (0..8)
        .filter_map(|index| Some((index, ttf_parser::Face::parse(&bytes, index).ok()?)))
        .min_by_key(|(_, face)| face.glyph_index('あ').is_none())?;
    let baseline = face
        .typographic_ascender()
        .map(|a| f32::from(a) / f32::from(face.units_per_em()))
        .filter(|&ratio| ratio > 0.0 && ratio <= 1.0);
    let font = FontVec::try_from_vec_and_index(bytes, index).ok()?;
    let baseline = baseline.unwrap_or_else(|| {
        (font.ascent_unscaled() / font.height_unscaled().max(1.0)).clamp(0.0, 1.0)
    });
    Some(Face { font, baseline })
}

// RealLive advances by a fixed em cell. PxScale measures the face's whole
// line box, which can be much taller than one em for CJK fonts.
fn cell_scale(pixels: f32, height: f32, em: f32, advance: f32, half_width: bool) -> PxScale {
    if em <= 0.0 || height <= 0.0 {
        return PxScale::from(pixels);
    }
    let y = pixels * height / em;
    // Keep wide Latin letters inside their half-width slots.
    let x = if half_width && advance > em * 0.5 {
        y * (em * 0.5 / advance)
    } else {
        y
    };
    PxScale { x, y }
}

impl FontSet {
    pub fn empty() -> Self {
        Self {
            faces: Vec::new(),
            primary: 0,
            cache: HashMap::new(),
        }
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            faces: load_face(bytes).into_iter().collect(),
            primary: 0,
            cache: HashMap::new(),
        }
    }

    /// `REALLIVE_FONT` (a path, or several separated by the platform path
    /// separator) followed by the system CJK fonts.
    pub fn load_system() -> Self {
        let mut faces = Vec::new();
        for bytes in game_fs::host_fonts() {
            faces.extend(load_face(bytes.as_ref().clone()));
        }
        if let Some(paths) = std::env::var_os("REALLIVE_FONT") {
            for path in std::env::split_paths(&paths) {
                if let Ok(bytes) = game_fs::read(&path) {
                    faces.extend(load_face(bytes));
                }
            }
        }
        for path in CANDIDATES.iter().chain(game_fs::ANDROID_CJK_FONTS) {
            if faces.len() >= 4 {
                break;
            }
            if let Ok(bytes) = game_fs::read(path) {
                faces.extend(load_face(bytes));
            }
        }
        Self {
            faces,
            primary: 0,
            cache: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    pub(crate) fn face_count(&self) -> usize {
        self.faces.len()
    }
    pub(crate) fn primary(&self) -> usize {
        self.primary
    }
    pub(crate) fn select_face(&mut self, index: usize) {
        if index < self.faces.len() && index != self.primary {
            self.primary = index;
            self.cache.clear();
        }
    }

    fn face_for(&self, character: char) -> Option<&FontVec> {
        let primary = &self.faces.get(self.primary)?.font;
        if primary.glyph_id(character).0 != 0 {
            return Some(primary);
        }
        self.faces
            .iter()
            .map(|face| &face.font)
            .find(|face| face.glyph_id(character).0 != 0)
            .or(Some(primary))
    }

    /// Rasterises `character` at `pixels` (the full-width cell size).
    pub fn glyph(&mut self, character: char, pixels: u32, bold: bool) -> Option<Rc<Glyph>> {
        let key = (character, pixels, bold);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        let rendered = self.rasterise(character, pixels, bold).map(Rc::new);
        if self.cache.len() > 8192 {
            self.cache.clear();
        }
        self.cache.insert(key, rendered.clone());
        rendered
    }

    fn rasterise(&self, character: char, pixels: u32, bold: bool) -> Option<Glyph> {
        let face = self.face_for(character)?;
        let id = face.glyph_id(character);
        let scale = cell_scale(
            pixels.max(1) as f32,
            face.height_unscaled(),
            face.units_per_em().unwrap_or(0.0),
            face.h_advance_unscaled(id),
            crate::nls::cell_width(character) == 1,
        );
        let scaled = face.as_scaled(scale);
        let advance = scaled.h_advance(id);
        let glyph = id.with_scale_and_position(scale, point(0.0, 0.0));
        let Some(outline) = face.outline_glyph(glyph) else {
            return Some(Glyph {
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                coverage: Vec::new(),
                advance,
            });
        };
        let bounds = outline.px_bounds();
        let extra = usize::from(bold);
        let width = bounds.width().ceil().max(0.0) as usize + extra;
        let height = bounds.height().ceil().max(0.0) as usize;
        let mut coverage = vec![0u8; width * height];
        outline.draw(|x, y, value| {
            let (x, y) = (x as usize, y as usize);
            if x < width && y < height {
                coverage[y * width + x] = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        });
        if bold {
            // Synthetic emboldening: widen strokes by one pixel.
            for row in coverage.chunks_mut(width) {
                for x in (1..width).rev() {
                    row[x] = row[x].max(row[x - 1]);
                }
            }
        }
        Some(Glyph {
            width,
            height,
            left: bounds.min.x.floor() as i32,
            top: bounds.min.y.floor() as i32,
            coverage,
            advance,
        })
    }

    /// Distance from the top of a `pixels`-high cell to the baseline.
    pub fn ascent(&self, pixels: u32) -> f32 {
        pixels as f32
            * self
                .faces
                .get(self.primary)
                .map_or(0.88, |face| face.baseline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_width_advance_matches_the_cell_across_line_heights() {
        for height in [1000.0, 1448.0] {
            let scale = cell_scale(28.0, height, 1000.0, 1000.0, false);
            assert_eq!(scale.x, scale.y);
            assert!((scale.x / height * 1000.0 - 28.0).abs() < 0.001);
        }
        assert_eq!(
            cell_scale(28.0, 1000.0, 0.0, 0.0, false),
            PxScale::from(28.0)
        );
    }

    #[test]
    fn only_wide_half_width_glyphs_need_horizontal_scaling() {
        let wide = cell_scale(28.0, 1448.0, 1000.0, 900.0, true);
        let narrow = cell_scale(28.0, 1448.0, 1000.0, 300.0, true);
        assert!((wide.x / 1448.0 * 900.0 - 14.0).abs() < 0.001);
        assert_eq!(wide.y, narrow.y);
        assert_eq!(narrow.x, narrow.y);
    }
}
