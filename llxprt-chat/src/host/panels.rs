//! Data-driven docks. No knowledge of projects, sessions, or chat. Panel callbacks
//! work in local coordinates; the same placement drives paint and hit testing.
use crate::ui::{Grid, InputEvent, Rect, Theme};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
    Fill,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mount {
    pub id: String,
    pub plugin: String,
    pub edge: Edge,
    #[serde(default)]
    pub size: u16,
}
impl Mount {
    pub fn new(id: &str, edge: Edge, size: u16) -> Self {
        Self {
            id: id.into(),
            plugin: id.into(),
            edge,
            size,
        }
    }
}
#[derive(Default, Clone, Debug)]
pub struct Surface {
    pub focus: Option<String>,
    pub areas: BTreeMap<String, Rect>,
}
impl Surface {
    pub fn hit(&self, x: u16, y: u16) -> Option<(&str, u16, u16)> {
        self.areas
            .iter()
            .find(|(_, a)| a.contains(x, y))
            .map(|(id, a)| (id.as_str(), x - a.x, y - a.y))
    }
}

/// Compiled plugins can mount more than once. Instance state belongs to M,
/// not the registry. A delegated view uses its caller's existing render path.
pub struct Panel<M, I> {
    pub visible: fn(&M, &str) -> bool,
    pub paint: fn(&mut M, &str, &Theme, bool, &mut Grid),
    pub input: fn(&mut M, &str, InputEvent) -> Option<I>,
}
pub struct Panels<M, I> {
    plugins: BTreeMap<String, Panel<M, I>>,
    mounts: Vec<Mount>,
}
impl<M, I> Default for Panels<M, I> {
    fn default() -> Self {
        Self {
            plugins: BTreeMap::new(),
            mounts: Vec::new(),
        }
    }
}
impl<M, I> Panels<M, I> {
    pub fn register(&mut self, name: &str, panel: Panel<M, I>) -> Result<(), String> {
        if self.plugins.contains_key(name) {
            return Err(format!("duplicate panel {name}"));
        }
        self.plugins.insert(name.into(), panel);
        Ok(())
    }
    pub fn configure(&mut self, mounts: Vec<Mount>) -> Result<(), String> {
        let mut ids = BTreeSet::new();
        for m in &mounts {
            if m.id.is_empty()
                || !ids.insert(m.id.clone())
                || !self.plugins.contains_key(&m.plugin)
                || (m.edge != Edge::Fill && m.size < 3)
            {
                return Err(format!("invalid panel mount {} ({})", m.id, m.plugin));
            }
        }
        if mounts.iter().filter(|m| m.edge == Edge::Fill).count() != 1 {
            return Err("layout needs exactly one fill panel".into());
        }
        self.mounts = mounts;
        Ok(())
    }
    pub fn instances<'a>(&'a self, plugin: &'a str) -> impl Iterator<Item = &'a str> {
        self.mounts
            .iter()
            .filter(move |m| m.plugin == plugin)
            .map(|m| m.id.as_str())
    }
    pub fn fill(&self) -> Option<&str> {
        self.mounts
            .iter()
            .find(|m| m.edge == Edge::Fill)
            .map(|m| m.id.as_str())
    }
    pub fn instance(&self, plugin: &str) -> Option<&str> {
        self.mounts
            .iter()
            .find(|m| m.plugin == plugin)
            .map(|m| m.id.as_str())
    }
    pub fn plugin(&self, id: &str) -> Option<&str> {
        self.mounts
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.plugin.as_str())
    }
    pub fn route(&self, model: &mut M, id: &str, event: InputEvent) -> Option<I> {
        (self.plugins.get(self.plugin(id)?)?.input)(model, id, event)
    }
    pub fn layout(&self, model: &M, surface: &mut Surface, area: Rect) {
        surface.areas.clear();
        let mut rest = area;
        for m in self.mounts.iter().filter(|m| m.edge != Edge::Fill) {
            if !(self.plugins[&m.plugin].visible)(model, &m.id) {
                continue;
            }
            let side = matches!(m.edge, Edge::Left | Edge::Right);
            if (side && rest.width.saturating_sub(m.size) < 38)
                || (!side && rest.height.saturating_sub(m.size) < 9)
            {
                if surface.focus.as_ref() == Some(&m.id) {
                    surface.areas.clear();
                    surface.areas.insert(m.id.clone(), area);
                    return;
                }
                continue;
            }
            let mut a = rest;
            if side {
                a.width = m.size;
                rest.width -= m.size;
                if m.edge == Edge::Left {
                    rest.x += m.size
                } else {
                    a.x += rest.width
                }
            } else {
                a.height = m.size;
                rest.height -= m.size;
                if m.edge == Edge::Top {
                    rest.y += m.size
                } else {
                    a.y += rest.height
                }
            }
            // Leave a gutter for the shared dock separator, outside the local hit map.
            if m.size > 3 {
                match m.edge {
                    Edge::Left => a.width -= 1,
                    Edge::Right => {
                        a.x += 1;
                        a.width -= 1
                    }
                    Edge::Top => a.height -= 1,
                    Edge::Bottom => {
                        a.y += 1;
                        a.height -= 1
                    }
                    Edge::Fill => {}
                }
            }
            surface.areas.insert(m.id.clone(), a);
        }
        if let Some(m) = self.mounts.iter().find(|m| m.edge == Edge::Fill) {
            surface.areas.insert(m.id.clone(), rest);
        }
        if surface
            .focus
            .as_ref()
            .is_some_and(|id| !surface.areas.contains_key(id))
        {
            surface.focus = None;
        }
    }
    pub fn paint(&self, model: &mut M, surface: &Surface, theme: &Theme, grid: &mut Grid) {
        for m in &self.mounts {
            let Some(&area) = surface.areas.get(&m.id) else {
                continue;
            };
            let focused = surface
                .focus
                .as_ref()
                .map_or(m.edge == Edge::Fill, |f| f == &m.id);
            let mut tile = Grid::new(area.width, area.height, grid.frame_no);
            tile.fill(Rect::full(area.width, area.height), theme.background());
            (self.plugins[&m.plugin].paint)(model, &m.id, theme, focused, &mut tile);
            grid.place(area, tile, focused);
            if m.size > 3 && surface.areas.len() > 1 {
                let style = theme.role(crate::ui::Role::Border);
                match m.edge {
                    Edge::Left | Edge::Right => {
                        let x = if m.edge == Edge::Left {
                            area.right()
                        } else {
                            area.x.saturating_sub(1)
                        };
                        for y in area.y..area.bottom() {
                            grid.set(x, y, '│', style);
                        }
                    }
                    Edge::Top | Edge::Bottom => {
                        let y = if m.edge == Edge::Top {
                            area.bottom()
                        } else {
                            area.y.saturating_sub(1)
                        };
                        for x in area.x..area.right() {
                            grid.set(x, y, '─', style);
                        }
                    }
                    Edge::Fill => {}
                }
            }
        }
    }
}
