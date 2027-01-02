use std::{cell::RefCell, collections::HashMap};

use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        gles::{GlesError, GlesFrame, GlesRenderer},
        utils::{CommitCounter, DamageBag, DamageSet, DamageSnapshot, OpaqueRegions},
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale},
};

use super::composition::CompositionNode;
use crate::ssd::LogicalRect;

/// Areas (global logical pixels) the next frame repaints although no drawn
/// element reports a change there, such as decoration updates.
///
/// Most belong to one window. An output draws everything at its place, so
/// only the areas matter there. A render texture of a composition draws some
/// windows, wherever it likes: it repaints for those windows only.
#[derive(Debug, Clone, Default)]
pub struct PendingDamage {
    entries: Vec<(Option<std::sync::Arc<str>>, LogicalRect)>,
}

impl PendingDamage {
    /// An area nobody owns, such as a whole output. Render textures repaint
    /// completely for it.
    pub fn add(&mut self, rect: LogicalRect) {
        self.entries.push((None, rect));
    }

    /// An area of window `window_id`.
    pub fn add_window(&mut self, window_id: &str, rect: LogicalRect) {
        self.extend_window(window_id, [rect]);
    }

    pub fn extend_window(&mut self, window_id: &str, rects: impl IntoIterator<Item = LogicalRect>) {
        // One window's areas come in a row.
        let mut owner = self
            .entries
            .last()
            .and_then(|(owner, _)| owner.clone())
            .filter(|owner| **owner == *window_id);
        for rect in rects {
            let owner = owner.get_or_insert_with(|| window_id.into()).clone();
            self.entries.push((Some(owner), rect));
        }
    }

    pub fn rects(&self) -> impl Iterator<Item = LogicalRect> + '_ {
        self.entries.iter().map(|(_, rect)| *rect)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Draws nothing; makes the damage tracker repaint `rect`, or, as an
/// output's [`element_for_output`], whatever its history holds.
#[derive(Clone)]
pub struct DamageOnlyElement {
    id: Id,
    rect: Rectangle<i32, Logical>,
    /// A [`RecordedDamage`]'s: where its area is, and the damage inside it.
    recorded: Option<(Rectangle<i32, Physical>, DamageSnapshot<i32, Physical>)>,
    /// An output's damage element: its damage so far, and the output's own
    /// rect, all of which is damage once a tracker falls behind the history.
    history: Option<(DamageSnapshot<i32, Logical>, Rectangle<i32, Logical>)>,
}

impl std::fmt::Debug for DamageOnlyElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DamageOnlyElement")
            .field("id", &self.id)
            .field("rect", &self.rect)
            .field("commit", &self.current_commit())
            .finish()
    }
}

/// Damage inside an area that is on screen for longer than one frame. Unlike
/// a [`DamageOnlyElement`] made for a frame, every output or capture that
/// shows its element repaints what was recorded since its own last frame.
#[derive(Debug)]
pub struct RecordedDamage {
    id: Id,
    damage: DamageBag<i32, Physical>,
}

impl Default for RecordedDamage {
    fn default() -> Self {
        Self {
            id: Id::new(),
            damage: DamageBag::default(),
        }
    }
}

impl RecordedDamage {
    /// Records `rects`, relative to the area.
    pub fn add(&mut self, rects: impl IntoIterator<Item = Rectangle<i32, Physical>>) {
        self.damage.add(rects);
    }

    /// The element for this frame, with the area at `geometry`.
    pub fn element(&self, geometry: Rectangle<i32, Physical>) -> DamageOnlyElement {
        DamageOnlyElement {
            id: self.id.clone(),
            rect: Rectangle::from_size((geometry.size.w, geometry.size.h).into()),
            recorded: Some((geometry, self.damage.snapshot())),
            history: None,
        }
    }
}

impl DamageOnlyElement {
    pub fn new(rect: Rectangle<i32, Logical>) -> Self {
        Self {
            id: Id::new(),
            rect,
            recorded: None,
            history: None,
        }
    }
}

/// An output's damage element, kept from frame to frame.
struct OutputDamage {
    id: Id,
    bag: DamageBag<i32, Logical>,
}

/// Commits a tracker may fall behind before it repaints the whole output.
const OUTPUT_DAMAGE_HISTORY: usize = 16;

thread_local! {
    static OUTPUT_DAMAGE: RefCell<HashMap<String, OutputDamage>> = RefCell::new(HashMap::new());
}

/// `rects` (global logical) as damage on output `name`, through one element
/// that stays in its scene: the same id, a fixed pixel at the output's
/// origin, its damage carried by commits. A fresh element per frame instead
/// moves everything under it down the stack, which the damage tracker
/// repaints in full, and repaints in full again the frame after, when it is
/// gone. Its damage is the output's, not its pixel's: the tracker clips
/// element damage to the output only. One pixel keeps it from overlapping
/// overlay-plane candidates.
pub fn element_for_output(
    name: &str,
    rects: &[LogicalRect],
    output_geo: Rectangle<i32, Logical>,
) -> DamageOnlyElement {
    let damage = elements_for_output(rects.iter().copied(), output_geo)
        .into_iter()
        .map(|element| element.rect);
    OUTPUT_DAMAGE.with_borrow_mut(|outputs| {
        let output = outputs
            .entry(name.to_owned())
            .or_insert_with(|| OutputDamage {
                id: Id::new(),
                bag: DamageBag::new(OUTPUT_DAMAGE_HISTORY),
            });
        let damage = damage.collect::<Vec<_>>();
        if !damage.is_empty() {
            output.bag.add(damage);
        }
        DamageOnlyElement {
            id: output.id.clone(),
            rect: Rectangle::from_size((1, 1).into()),
            recorded: None,
            history: Some((output.bag.snapshot(), Rectangle::from_size(output_geo.size))),
        }
    })
}

/// Forget output `name`'s damage element (the output went away).
pub fn forget_output(name: &str) {
    OUTPUT_DAMAGE.with_borrow_mut(|outputs| outputs.remove(name));
}

impl Element for DamageOnlyElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        match (&self.recorded, &self.history) {
            (Some((_, damage)), _) => damage.current_commit(),
            (None, Some((history, _))) => history.current_commit(),
            (None, None) => CommitCounter::default(),
        }
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size(
            self.rect
                .size
                .to_f64()
                .to_buffer(1.0, smithay::utils::Transform::Normal),
        )
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match &self.recorded {
            Some((geometry, _)) => *geometry,
            None => self.rect.to_physical_precise_round(scale),
        }
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        // An output's damage lies anywhere on the output, not in its pixel.
        if let Some((history, output)) = &self.history {
            return match history.damage_since(commit) {
                Some(damage) => damage
                    .iter()
                    .map(|rect| rect.to_physical_precise_up(scale))
                    .collect(),
                None => DamageSet::from_slice(&[output.to_physical_precise_up(scale)]),
            };
        }
        let area = Rectangle::from_size(self.geometry(scale).size);
        let damage = match &self.recorded {
            Some((_, damage)) => damage.damage_since(commit),
            None if commit == Some(self.current_commit()) => Some(DamageSet::default()),
            None => None,
        };
        damage.map_or_else(
            || DamageSet::from_slice(&[area]),
            |damage| {
                damage
                    .into_iter()
                    .filter_map(|rect| rect.intersection(area))
                    .collect()
            },
        )
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        0.0
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlesRenderer> for DamageOnlyElement {
    fn draw(
        &self,
        _frame: &mut GlesFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), GlesError> {
        Ok(())
    }

    fn underlying_storage(&self, _renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

pub fn elements_for_output(
    rects: impl IntoIterator<Item = LogicalRect>,
    output_geo: Rectangle<i32, Logical>,
) -> Vec<DamageOnlyElement> {
    rects
        .into_iter()
        .filter_map(|rect| {
            let left = rect.x.max(output_geo.loc.x);
            let top = rect.y.max(output_geo.loc.y);
            let right = (rect.x + rect.width).min(output_geo.loc.x + output_geo.size.w);
            let bottom = (rect.y + rect.height).min(output_geo.loc.y + output_geo.size.h);
            (right > left && bottom > top).then(|| {
                DamageOnlyElement::new(Rectangle::new(
                    Point::from((left - output_geo.loc.x, top - output_geo.loc.y)),
                    (right - left, bottom - top).into(),
                ))
            })
        })
        .collect()
}

/// The part of `damage` a render texture showing `nodes` repaints. `geo` is
/// the texture's place in the global space before the offset of each
/// `<Windows>` node.
pub fn elements_for_texture(
    damage: &PendingDamage,
    nodes: &[CompositionNode],
    geo: Rectangle<i32, Logical>,
) -> Vec<DamageOnlyElement> {
    if damage.entries.iter().any(|(owner, _)| owner.is_none()) {
        return vec![DamageOnlyElement::new(Rectangle::from_size(geo.size))];
    }
    let mut elements = Vec::new();
    for node in nodes {
        let CompositionNode::Windows {
            windows,
            offset_x,
            offset_y,
        } = node
        else {
            continue;
        };
        let mut rects: Vec<LogicalRect> = Vec::new();
        for (owner, rect) in &damage.entries {
            let shown = windows.as_ref().is_none_or(|ids| {
                owner
                    .as_ref()
                    .is_some_and(|owner| ids.iter().any(|id| **id == **owner))
            });
            if shown && !rects.contains(rect) {
                rects.push(*rect);
            }
        }
        let shown_from = geo.loc - Point::from((*offset_x, *offset_y));
        elements.extend(elements_for_output(
            rects,
            Rectangle::new(shown_from, geo.size),
        ));
    }
    elements
}

#[cfg(test)]
mod tests {
    use smithay::{backend::renderer::damage::OutputDamageTracker, utils::Transform};

    use super::*;

    fn rect(x: i32, y: i32, width: i32, height: i32) -> LogicalRect {
        LogicalRect::new(x, y, width, height)
    }

    fn windows(ids: Option<&[&str]>, offset_x: i32, offset_y: i32) -> CompositionNode {
        CompositionNode::Windows {
            windows: ids.map(|ids| ids.iter().map(|id| id.to_string()).collect()),
            offset_x,
            offset_y,
        }
    }

    fn areas(
        damage: &PendingDamage,
        nodes: &[CompositionNode],
        geo: Rectangle<i32, Logical>,
    ) -> Vec<(i32, i32, i32, i32)> {
        elements_for_texture(damage, nodes, geo)
            .iter()
            .map(|element| {
                let rect = element.rect;
                (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h)
            })
            .collect()
    }

    /// The window switcher: one texture per window, framed with a margin.
    #[test]
    fn a_texture_repaints_only_for_the_windows_it_shows() {
        let mut damage = PendingDamage::default();
        damage.add_window("a", rect(2100, 200, 400, 300));
        damage.add_window("a", rect(2100, 200, 400, 300));
        damage.add_window("b", rect(2500, 200, 50, 20));
        // The output is at x = 2000 and the texture of "a" has a 48 px margin.
        let geo = Rectangle::new((2000, 0).into(), (496, 396).into());
        let offset = |x: i32, y: i32| (2000 - x + 48, 48 - y);
        let (x, y) = offset(2100, 200);
        assert_eq!(
            areas(&damage, &[windows(Some(&["a"]), x, y)], geo),
            [(48, 48, 400, 300)]
        );
        let (x, y) = offset(2500, 200);
        assert_eq!(
            areas(&damage, &[windows(Some(&["b"]), x, y)], geo),
            [(48, 48, 50, 20)]
        );
        assert!(areas(&damage, &[windows(Some(&["c"]), x, y)], geo).is_empty());
        assert!(areas(&damage, &[CompositionNode::LayerPopups], geo).is_empty());
        // The output's own stack shows all of them where they are.
        assert_eq!(
            areas(&damage, &[windows(None, 0, 0)], geo),
            [(100, 200, 396, 196)],
        );
        assert_eq!(damage.rects().count(), 3);
    }

    #[test]
    fn damage_of_no_window_repaints_every_texture() {
        let mut damage = PendingDamage::default();
        damage.add_window("a", rect(0, 0, 10, 10));
        damage.add(rect(0, 0, 1920, 1080));
        // Also beyond the output, which a texture may be larger than.
        let geo = Rectangle::new((0, 0).into(), (2016, 1176).into());
        for nodes in [
            vec![windows(Some(&["b"]), 48, 48)],
            vec![CompositionNode::LayerPopups],
        ] {
            assert_eq!(areas(&damage, &nodes, geo), [(0, 0, 2016, 1176)]);
        }
        damage.clear();
        assert!(damage.is_empty());
        assert!(areas(&damage, &[windows(None, 0, 0)], geo).is_empty());
    }

    /// What an age-1 tracker repaints for one frame of `elements`.
    fn damage(
        tracker: &mut OutputDamageTracker,
        elements: &[DamageOnlyElement],
    ) -> Vec<Rectangle<i32, Physical>> {
        tracker
            .damage_output(1, elements)
            .unwrap()
            .0
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn output_element_damages_only_its_rects_and_never_the_frame_after() {
        let output = Rectangle::from_size((800, 600).into());
        let mut tracker = OutputDamageTracker::new((800, 600), 1.0, Transform::Normal);
        // Something under it, which must never be repainted because it moved down the stack.
        let below = DamageOnlyElement::new(Rectangle::new((100, 100).into(), (300, 200).into()));
        let frame = |rects: &[LogicalRect]| {
            vec![element_for_output("test-a", rects, output), below.clone()]
        };

        assert!(
            !damage(&mut tracker, &frame(&[])).is_empty(),
            "first frame repaints"
        );
        assert!(damage(&mut tracker, &frame(&[])).is_empty());
        let clock = LogicalRect::new(45, 94, 202, 202);
        assert_eq!(
            damage(&mut tracker, &frame(&[clock])),
            vec![Rectangle::new((45, 94).into(), (202, 202).into())]
        );
        assert!(
            damage(&mut tracker, &frame(&[])).is_empty(),
            "no follow-up frame"
        );
        // Clipped to the output, which may sit anywhere in the layout.
        let offset = Rectangle::new((800, 0).into(), (800, 600).into());
        let mut offset_tracker = OutputDamageTracker::new((800, 600), 1.0, Transform::Normal);
        let offset_frame =
            |rects: &[LogicalRect]| vec![element_for_output("test-b", rects, offset)];
        damage(&mut offset_tracker, &offset_frame(&[]));
        assert_eq!(
            damage(
                &mut offset_tracker,
                &offset_frame(&[LogicalRect::new(700, 10, 200, 20)])
            ),
            vec![Rectangle::new((0, 10).into(), (100, 20).into())]
        );
    }

    #[test]
    fn output_element_repaints_everything_for_a_tracker_that_fell_behind() {
        let output = Rectangle::from_size((800, 600).into());
        let mut tracker = OutputDamageTracker::new((800, 600), 1.0, Transform::Normal);
        damage(&mut tracker, &[element_for_output("test-c", &[], output)]);
        for _ in 0..=OUTPUT_DAMAGE_HISTORY {
            element_for_output("test-c", &[LogicalRect::new(0, 0, 10, 10)], output);
        }
        let element = element_for_output("test-c", &[], output);
        assert_eq!(
            damage(&mut tracker, &[element]),
            vec![Rectangle::from_size((800, 600).into())]
        );
    }
}
