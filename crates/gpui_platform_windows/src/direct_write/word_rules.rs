//! Finds out whether a font shapes the words around a space as if each of them stood alone.

use gpui::GlyphId;
use skrifa::{
    Tag,
    raw::{
        FontData, FontRead, ReadError,
        collections::IntSet,
        tables::{
            gdef::Gdef,
            gpos::{CursivePos, Gpos, PairPos, PositionSubtables, SinglePos, ValueRecord},
            gsub::{
                AlternateSubst, Gsub, LigatureSubst, MultipleSubst, ReverseChainSingleSubst,
                SingleSubst, SubstitutionSubtables,
            },
            layout::{
                ChainedSequenceContext, ClassDef, CoverageTable, LookupFlag, SequenceContext,
                SequenceLookupRecord,
            },
        },
        types::GlyphId as RawGlyphId,
    },
};
use windows::Win32::Graphics::DirectWrite::IDWriteFontFace3;

use super::FontTable;

/// Scripts whose letters are never part of a simple word.
const OTHER_SCRIPTS: [Tag; 2] = [Tag::new(b"arab"), Tag::new(b"hebr")];

/// Enough for the largest fonts of Windows. Overlapping tables could take billions of steps.
const MAX_STEPS: usize = 1 << 21;

/// Whether no feature of a font moves or replaces a glyph because of a space next to it, or the
/// space because of a glyph. Kerning of "A" and a space is an example of what this looks for.
///
/// A font whose tables can't be read counts as having such a feature.
pub(super) fn keeps_words_apart(font_face: &IDWriteFontFace3, space: GlyphId) -> bool {
    let table = |tag: &[u8; 4]| FontTable::new(font_face, *tag);
    let (definitions, substitutions, positions) = (table(b"GDEF"), table(b"GSUB"), table(b"GPOS"));
    let tables = Tables {
        definitions: definitions.as_deref(),
        substitutions: substitutions.as_deref(),
        positions: positions.as_deref(),
        has_old_kerning: table(b"kern").is_some(),
    };
    tables.check(space).is_some()
}

struct Tables<'a> {
    definitions: Option<&'a [u8]>,
    substitutions: Option<&'a [u8]>,
    positions: Option<&'a [u8]>,
    has_old_kerning: bool,
}

impl Tables<'_> {
    fn check(&self, space: GlyphId) -> Option<()> {
        let mut rules = SpaceRules {
            space: RawGlyphId::new(space.0),
            steps_left: MAX_STEPS,
            pending_lookups: Vec::new(),
        };
        if let Some(table) = self.definitions {
            rules.check_glyph_class(table)?;
        }
        if let Some(table) = self.substitutions {
            rules.check_substitutions(table)?;
        }
        match self.positions {
            Some(table) => rules.check_positions(table, self.has_old_kerning),
            None => (!self.has_old_kerning).then_some(()),
        }
    }
}

/// The checks return `None` if they find a rule for the space, or can't read a table.
struct SpaceRules {
    space: RawGlyphId,
    steps_left: usize,
    pending_lookups: Vec<u16>,
}

impl SpaceRules {
    fn check_glyph_class(&mut self, table: &[u8]) -> Option<()> {
        const MARK: u32 = 3;

        let table = Gdef::read(FontData::new(table)).ok()?;
        match table.glyph_class_def() {
            // Lookups can skip marks and apply to the glyphs around them.
            Some(classes) => (classes.ok()?.get(self.space) != MARK).then_some(()),
            None => Some(()),
        }
    }

    fn check_substitutions(&mut self, table: &[u8]) -> Option<()> {
        let table = Gsub::read(FontData::new(table)).ok()?;
        let features = table
            .collect_features(&simple_scripts(), &IntSet::all(), &IntSet::all())
            .ok()?;
        let lookups = table.collect_lookups(&features).ok()?;
        if lookups.is_empty() {
            return Some(());
        }
        let list = table.lookup_list().ok()?.lookups();
        self.check_lookups(lookups, |rules, index| {
            let lookup = list.get(index.into()).ok()?;
            check_flag(lookup.lookup_flag())?;
            match lookup.subtables().ok()? {
                SubstitutionSubtables::Single(subtables) => {
                    subtables
                        .iter()
                        .try_for_each(|subtable| match subtable.ok()? {
                            SingleSubst::Format1(subtable) => {
                                rules.check_coverage(subtable.coverage())
                            }
                            SingleSubst::Format2(subtable) => {
                                rules.check_coverage(subtable.coverage())
                            }
                            _ => None,
                        })
                }
                SubstitutionSubtables::Multiple(subtables) => {
                    subtables
                        .iter()
                        .try_for_each(|subtable| match subtable.ok()? {
                            MultipleSubst::Format1(subtable) => {
                                rules.check_coverage(subtable.coverage())
                            }
                            _ => None,
                        })
                }
                SubstitutionSubtables::Alternate(subtables) => {
                    subtables
                        .iter()
                        .try_for_each(|subtable| match subtable.ok()? {
                            AlternateSubst::Format1(subtable) => {
                                rules.check_coverage(subtable.coverage())
                            }
                            _ => None,
                        })
                }
                SubstitutionSubtables::Ligature(subtables) => subtables
                    .iter()
                    .try_for_each(|subtable| rules.check_ligatures(&subtable.ok()?)),
                SubstitutionSubtables::Contextual(subtables) => subtables
                    .iter()
                    .try_for_each(|subtable| rules.check_context(&subtable.ok()?)),
                SubstitutionSubtables::ChainContextual(subtables) => subtables
                    .iter()
                    .try_for_each(|subtable| rules.check_chained_context(&subtable.ok()?)),
                SubstitutionSubtables::Reverse(subtables) => subtables
                    .iter()
                    .try_for_each(|subtable| rules.check_reverse(&subtable.ok()?)),
                SubstitutionSubtables::EmptyExtension => Some(()),
            }
        })
    }

    fn check_positions(&mut self, table: &[u8], has_old_kerning: bool) -> Option<()> {
        let table = Gpos::read(FontData::new(table)).ok()?;
        let scripts = simple_scripts();
        if has_old_kerning {
            // The old table is only out of use in a font with the feature.
            let kerning = IntSet::from_iter([Tag::new(b"kern")]);
            let features = table
                .collect_features(&scripts, &IntSet::all(), &kerning)
                .ok()?;
            if features.is_empty() {
                return None;
            }
        }
        let features = table
            .collect_features(&scripts, &IntSet::all(), &IntSet::all())
            .ok()?;
        let lookups = table.collect_lookups(&features).ok()?;
        if lookups.is_empty() {
            return Some(());
        }
        let list = table.lookup_list().ok()?.lookups();
        self.check_lookups(lookups, |rules, index| {
            let lookup = list.get(index.into()).ok()?;
            check_flag(lookup.lookup_flag())?;
            match lookup.subtables().ok()? {
                PositionSubtables::Single(subtables) => {
                    subtables
                        .iter()
                        .try_for_each(|subtable| match subtable.ok()? {
                            SinglePos::Format1(subtable) => {
                                rules.check_coverage(subtable.coverage())
                            }
                            SinglePos::Format2(subtable) => {
                                rules.check_coverage(subtable.coverage())
                            }
                            _ => None,
                        })
                }
                PositionSubtables::Pair(subtables) => subtables
                    .iter()
                    .try_for_each(|subtable| rules.check_pairs(&subtable.ok()?)),
                PositionSubtables::Cursive(subtables) => {
                    subtables
                        .iter()
                        .try_for_each(|subtable| match subtable.ok()? {
                            CursivePos::Format1(subtable) => {
                                rules.check_coverage(subtable.coverage())
                            }
                            _ => None,
                        })
                }
                PositionSubtables::Contextual(subtables) => subtables
                    .iter()
                    .try_for_each(|subtable| rules.check_context(&subtable.ok()?)),
                PositionSubtables::ChainContextual(subtables) => subtables
                    .iter()
                    .try_for_each(|subtable| rules.check_chained_context(&subtable.ok()?)),
                // Simple words have no marks to attach.
                PositionSubtables::MarkToBase(_)
                | PositionSubtables::MarkToLig(_)
                | PositionSubtables::MarkToMark(_)
                | PositionSubtables::EmptyExtension => Some(()),
            }
        })
    }

    /// Checks the lookups of features and the lookups that those apply in a context.
    fn check_lookups(
        &mut self,
        mut found: IntSet<u16>,
        mut check: impl FnMut(&mut Self, u16) -> Option<()>,
    ) -> Option<()> {
        self.pending_lookups.clear();
        self.pending_lookups.extend(found.iter());
        while let Some(index) = self.pending_lookups.pop() {
            let known = self.pending_lookups.len();
            self.step(1)?;
            check(self, index)?;
            let mut end = known;
            for position in known..self.pending_lookups.len() {
                let nested = self.pending_lookups[position];
                if found.insert(nested) {
                    self.pending_lookups[end] = nested;
                    end += 1;
                }
            }
            self.pending_lookups.truncate(end);
        }
        Some(())
    }

    fn step(&mut self, count: usize) -> Option<()> {
        self.steps_left = self.steps_left.checked_sub(count)?;
        Some(())
    }

    fn check_coverage(&mut self, coverage: Result<CoverageTable, ReadError>) -> Option<()> {
        self.step(1)?;
        coverage.ok()?.get(self.space).is_none().then_some(())
    }

    fn check_glyphs<G: Into<RawGlyphId>>(
        &mut self,
        mut glyphs: impl ExactSizeIterator<Item = G>,
    ) -> Option<()> {
        self.step(1 + glyphs.len())?;
        glyphs.all(|glyph| glyph.into() != self.space).then_some(())
    }

    fn check_classes(
        &mut self,
        mut classes: impl ExactSizeIterator<Item = u16>,
        class_of_space: u32,
    ) -> Option<()> {
        self.step(1 + classes.len())?;
        classes
            .all(|class| u32::from(class) != class_of_space)
            .then_some(())
    }

    fn class_of_space(&self, classes: Result<ClassDef, ReadError>) -> Option<u32> {
        Some(classes.ok()?.get(self.space))
    }

    fn add_lookups(&mut self, records: &[SequenceLookupRecord]) -> Option<()> {
        self.step(records.len())?;
        self.pending_lookups
            .extend(records.iter().map(SequenceLookupRecord::lookup_list_index));
        Some(())
    }

    fn check_ligatures(&mut self, table: &LigatureSubst) -> Option<()> {
        let LigatureSubst::Format1(table) = table else {
            return None;
        };
        self.check_coverage(table.coverage())?;
        for ligatures in table.ligature_sets().iter() {
            for ligature in ligatures.ok()?.ligatures().iter() {
                let ligature = ligature.ok()?;
                self.check_glyphs(ligature.component_glyph_ids().iter().map(|id| id.get()))?;
            }
        }
        Some(())
    }

    fn check_reverse(&mut self, table: &ReverseChainSingleSubst) -> Option<()> {
        let ReverseChainSingleSubst::Format1(table) = table else {
            return None;
        };
        self.check_coverage(table.coverage())?;
        for coverage in table
            .backtrack_coverages()
            .iter()
            .chain(table.lookahead_coverages().iter())
        {
            self.check_coverage(coverage)?;
        }
        Some(())
    }

    fn check_context(&mut self, context: &SequenceContext) -> Option<()> {
        match context {
            SequenceContext::Format1(context) => {
                self.check_coverage(context.coverage())?;
                for rules in context.seq_rule_sets().iter().flatten() {
                    for rule in rules.ok()?.seq_rules().iter() {
                        let rule = rule.ok()?;
                        self.check_glyphs(rule.input_sequence().iter().map(|id| id.get()))?;
                        self.add_lookups(rule.seq_lookup_records())?;
                    }
                }
            }
            SequenceContext::Format2(context) => {
                self.check_coverage(context.coverage())?;
                let class = self.class_of_space(context.class_def())?;
                for rules in context.class_seq_rule_sets().iter().flatten() {
                    for rule in rules.ok()?.class_seq_rules().iter() {
                        let rule = rule.ok()?;
                        let input = rule.input_sequence().iter().map(|class| class.get());
                        self.check_classes(input, class)?;
                        self.add_lookups(rule.seq_lookup_records())?;
                    }
                }
            }
            SequenceContext::Format3(context) => {
                for coverage in context.coverages().iter() {
                    self.check_coverage(coverage)?;
                }
                self.add_lookups(context.seq_lookup_records())?;
            }
            _ => return None,
        }
        Some(())
    }

    fn check_chained_context(&mut self, context: &ChainedSequenceContext) -> Option<()> {
        match context {
            ChainedSequenceContext::Format1(context) => {
                self.check_coverage(context.coverage())?;
                for rules in context.chained_seq_rule_sets().iter().flatten() {
                    for rule in rules.ok()?.chained_seq_rules().iter() {
                        let rule = rule.ok()?;
                        for glyphs in [
                            rule.backtrack_sequence(),
                            rule.input_sequence(),
                            rule.lookahead_sequence(),
                        ] {
                            self.check_glyphs(glyphs.iter().map(|id| id.get()))?;
                        }
                        self.add_lookups(rule.seq_lookup_records())?;
                    }
                }
            }
            ChainedSequenceContext::Format2(context) => {
                self.check_coverage(context.coverage())?;
                let backtrack = self.class_of_space(context.backtrack_class_def())?;
                let input = self.class_of_space(context.input_class_def())?;
                let lookahead = self.class_of_space(context.lookahead_class_def())?;
                for rules in context.chained_class_seq_rule_sets().iter().flatten() {
                    for rule in rules.ok()?.chained_class_seq_rules().iter() {
                        let rule = rule.ok()?;
                        for (classes, class_of_space) in [
                            (rule.backtrack_sequence(), backtrack),
                            (rule.input_sequence(), input),
                            (rule.lookahead_sequence(), lookahead),
                        ] {
                            let classes = classes.iter().map(|class| class.get());
                            self.check_classes(classes, class_of_space)?;
                        }
                        self.add_lookups(rule.seq_lookup_records())?;
                    }
                }
            }
            ChainedSequenceContext::Format3(context) => {
                for coverage in context
                    .backtrack_coverages()
                    .iter()
                    .chain(context.input_coverages().iter())
                    .chain(context.lookahead_coverages().iter())
                {
                    self.check_coverage(coverage)?;
                }
                self.add_lookups(context.seq_lookup_records())?;
            }
            _ => return None,
        }
        Some(())
    }

    fn check_pairs(&mut self, pairs: &PairPos) -> Option<()> {
        match pairs {
            PairPos::Format1(pairs) => {
                self.check_coverage(pairs.coverage())?;
                for pairs in pairs.pair_sets().iter() {
                    let pairs = pairs.ok()?.pair_value_records();
                    self.step(1 + pairs.len())?;
                    for pair in pairs.iter() {
                        if RawGlyphId::from(pair.ok()?.second_glyph()) == self.space {
                            return None;
                        }
                    }
                }
            }
            PairPos::Format2(pairs) => {
                self.check_coverage(pairs.coverage())?;
                let class = self.class_of_space(pairs.class_def2())?;
                for first in pairs.class1_records().iter() {
                    self.step(1)?;
                    let pair = first.ok()?.class2_records().get(class as usize).ok()?;
                    check_value(pair.value_record1())?;
                    check_value(pair.value_record2())?;
                }
            }
            _ => return None,
        }
        Some(())
    }
}

fn simple_scripts() -> IntSet<Tag> {
    let mut scripts = IntSet::all();
    scripts.remove_all(OTHER_SCRIPTS);
    scripts
}

/// A lookup that skips letters can apply to glyphs on both sides of a space.
fn check_flag(flag: LookupFlag) -> Option<()> {
    let skips_letters =
        LookupFlag::IGNORE_BASE_GLYPHS.to_bits() | LookupFlag::IGNORE_LIGATURES.to_bits();
    (flag.to_bits() & skips_letters == 0).then_some(())
}

fn check_value(value: &ValueRecord) -> Option<()> {
    let has_no_distance = [
        value.x_placement(),
        value.y_placement(),
        value.x_advance(),
        value.y_advance(),
    ]
    .into_iter()
    .flatten()
    .all(|distance| distance == 0);
    let has_device = value.x_placement_device().is_some()
        || value.y_placement_device().is_some()
        || value.x_advance_device().is_some()
        || value.y_advance_device().is_some();
    (has_no_distance && !has_device).then_some(())
}

#[cfg(test)]
mod tests {
    use anyhow::{Context as _, Result};
    use gpui::{GlyphId, PlatformTextSystem as _, font};
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use skrifa::raw::{FontRef, TableProvider as _, types::Tag};

    use super::{Tables, keeps_words_apart};
    use crate::direct_write::DirectWriteTextSystem;

    const PLEX: &[u8] =
        include_bytes!("../../../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf");

    #[test]
    fn finds_rules_for_the_space() -> Result<()> {
        let system = DirectWriteTextSystem::new()?;
        for (family, expected) in [("Segoe UI", true), ("Arial", false)] {
            let font_id = system.font_id(&font(family))?;
            let space = system.glyph_for_char(font_id, ' ').context("no space")?;
            let state = system.state.read();
            let font_face = &state.fonts[font_id.0].font_face;
            assert_eq!(keeps_words_apart(font_face, space), expected, "{family}");
        }
        Ok(())
    }

    #[test]
    fn finds_kerning_of_any_glyph() -> Result<()> {
        let font = FontRef::new(PLEX)?;
        let table = |tag: &[u8; 4]| font.data_for_tag(Tag::new(tag)).map(|data| data.as_bytes());
        let tables = Tables {
            definitions: table(b"GDEF"),
            substitutions: table(b"GSUB"),
            positions: table(b"GPOS"),
            has_old_kerning: false,
        };
        let cmap = font.cmap()?;
        let glyph = |character: char| {
            let id = cmap.map_codepoint(character).context("no glyph")?;
            anyhow::Ok(GlyphId(id.to_u32()))
        };
        assert!(tables.check(glyph(' ')?).is_some());
        assert!(tables.check(glyph('V')?).is_none());
        assert!(tables.check(glyph('f')?).is_none());
        let only_old_kerning = Tables {
            positions: None,
            has_old_kerning: true,
            ..tables
        };
        assert!(only_old_kerning.check(glyph(' ')?).is_none());
        Ok(())
    }

    #[test]
    fn survives_damaged_tables() -> Result<()> {
        let font = FontRef::new(PLEX)?;
        let table = |tag: &[u8; 4]| {
            let data = font.data_for_tag(Tag::new(tag)).context("no table")?;
            anyhow::Ok(data.as_bytes().to_vec())
        };
        let tables = [table(b"GDEF")?, table(b"GSUB")?, table(b"GPOS")?];
        let mut rng = StdRng::seed_from_u64(1);
        for _ in 0..200 {
            let mut damaged = tables.clone();
            for table in &mut damaged {
                // The start of a table has the offsets of everything else.
                for end in [64, 1024, table.len()] {
                    let position = rng.random_range(0..end.min(table.len()));
                    table[position] = rng.random();
                }
                if rng.random_bool(0.2) {
                    table.truncate(rng.random_range(0..table.len()));
                }
            }
            let [definitions, substitutions, positions] = &damaged;
            // Either answer is fine, as long as there is one.
            let _ = Tables {
                definitions: Some(definitions),
                substitutions: Some(substitutions),
                positions: Some(positions),
                has_old_kerning: false,
            }
            .check(GlyphId(rng.random_range(0..1000)));
        }
        Ok(())
    }
}
