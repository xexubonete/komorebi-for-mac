use crate::DEFAULT_CONTAINER_PADDING;
use crate::DEFAULT_WORKSPACE_PADDING;
use crate::container::Container;
use crate::core::DefaultLayout;
use crate::core::FloatingLayerBehaviour;
use crate::core::Layout;
use crate::core::OperationDirection;
use crate::core::Rect;
use crate::core::WindowHidingPosition;
use crate::macos_api::MacosApi;
use crate::ring::Ring;
use crate::static_config::Wallpaper;
use crate::workspace::Workspace;
use crate::workspace::WorkspaceGlobals;
use crate::workspace::WorkspaceLayer;
use color_eyre::eyre;
use color_eyre::eyre::OptionExt;
use serde::Deserialize;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;

#[derive(Debug, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub alphanumeric_serial_number: String,
    pub manufacturer_id: String,
    pub product_name: String,
    pub legacy_manufacturer_id: String,
    pub product_id: String,
    pub serial_number: u32,
    pub week_of_manufacture: String,
    pub year_of_manufacture: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MonitorInformation {
    pub id: u32,
    pub device: String,
    pub serial_number_id: String,
    pub size: Rect,
}

impl From<&Monitor> for MonitorInformation {
    fn from(value: &Monitor) -> Self {
        Self {
            id: value.id,
            device: value.device.clone(),
            serial_number_id: value.serial_number_id.clone(),
            size: value.size,
        }
    }
}

impl_ring_elements!(Monitor, Workspace);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Monitor {
    pub id: u32,
    pub device: String,
    pub serial_number_id: String,
    pub workspaces: Ring<Workspace>,
    pub size: Rect,
    pub work_area_offset: Option<Rect>,
    pub work_area_size: Rect,
    pub window_based_work_area_offset: Option<Rect>,
    pub window_based_work_area_offset_limit: isize,
    pub container_padding: Option<i32>,
    pub workspace_padding: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_focused_workspace: Option<usize>,
    pub wallpaper: Option<Wallpaper>,
    pub floating_layer_behaviour: Option<FloatingLayerBehaviour>,
    pub window_hiding_position: WindowHidingPosition,
}

pub fn new(
    id: u32,
    size: Rect,
    work_area_size: Rect,
    device: String,
    serial_number_id: String,
) -> Monitor {
    let mut workspaces = Ring::default();
    workspaces.elements_mut().push_back(Workspace::default());

    Monitor {
        id,
        device,
        serial_number_id,
        size,
        work_area_size,
        work_area_offset: None,
        window_based_work_area_offset: None,
        window_based_work_area_offset_limit: 1,
        workspaces,
        last_focused_workspace: None,
        container_padding: None,
        workspace_padding: None,
        wallpaper: None,
        floating_layer_behaviour: None,
        window_hiding_position: WindowHidingPosition::default(),
    }
}

impl Monitor {
    #[allow(clippy::field_reassign_with_default)]
    pub fn new(
        id: u32,
        size: Rect,
        work_area_size: Rect,
        device: &str,
        serial_number_id: &str,
    ) -> Self {
        let mut workspaces = Ring::default();
        workspaces.elements_mut().push_back(Workspace::default());

        Self {
            id,
            device: device.to_string(),
            serial_number_id: serial_number_id.to_string(),
            workspaces,
            size,
            work_area_offset: None,
            work_area_size,
            window_based_work_area_offset: None,
            window_based_work_area_offset_limit: 1,
            container_padding: None,
            workspace_padding: None,
            last_focused_workspace: None,
            wallpaper: None,
            floating_layer_behaviour: None,
            window_hiding_position: WindowHidingPosition::default(),
        }
    }

    pub fn placeholder() -> Self {
        Self {
            // temp
            id: 2051316,
            device: "".to_string(),
            serial_number_id: "PLACEHOLDER".to_string(),
            size: Default::default(),
            work_area_size: Default::default(),
            work_area_offset: None,
            window_based_work_area_offset: None,
            window_based_work_area_offset_limit: 0,
            workspaces: Default::default(),
            last_focused_workspace: None,
            container_padding: None,
            workspace_padding: None,
            wallpaper: None,
            floating_layer_behaviour: None,
            window_hiding_position: WindowHidingPosition::default(),
        }
    }

    #[tracing::instrument(skip_all)]
    pub fn update_focused_workspace(&mut self, offset: Option<Rect>) -> eyre::Result<()> {
        let offset = if self.work_area_offset.is_some() {
            self.work_area_offset
        } else {
            offset
        };

        let focused_workspace_idx = self.focused_workspace_idx();
        self.update_workspace_globals(focused_workspace_idx, offset);
        self.focused_workspace_mut()
            .ok_or_eyre("there is no workspace")?
            .update()?;

        Ok(())
    }

    /// Updates the `globals` field of workspace with index `workspace_idx`
    /// Give every workspace the work area of this monitor, not only the focused one
    ///
    /// A workspace that is put away is hidden on the display that its work area is on, so after
    /// the display of a monitor changes, the workspaces that are not showing would be hidden on
    /// the display that is gone, and their windows would be left in view.
    pub fn update_all_workspace_globals(&mut self, offset: Option<Rect>) {
        for idx in 0..self.workspaces().len() {
            self.update_workspace_globals(idx, offset);
        }
    }

    pub fn update_workspace_globals(&mut self, workspace_idx: usize, offset: Option<Rect>) {
        let container_padding = self
            .container_padding
            .or(Some(DEFAULT_CONTAINER_PADDING.load(Ordering::Relaxed)));
        let workspace_padding = self
            .workspace_padding
            .or(Some(DEFAULT_WORKSPACE_PADDING.load(Ordering::Relaxed)));
        let (border_width, border_offset) = (0, 0);
        let work_area = self.work_area_size;
        let work_area_offset = self.work_area_offset.or(offset);
        let window_based_work_area_offset = self.window_based_work_area_offset;
        let window_based_work_area_offset_limit = self.window_based_work_area_offset_limit;
        let floating_layer_behaviour = self.floating_layer_behaviour;
        let window_hiding_position = self.window_hiding_position;

        if let Some(workspace) = self.workspaces_mut().get_mut(workspace_idx) {
            workspace.globals = WorkspaceGlobals {
                container_padding,
                workspace_padding,
                border_width,
                border_offset,
                work_area,
                work_area_offset,
                window_based_work_area_offset,
                window_based_work_area_offset_limit,
                floating_layer_behaviour,
                window_hiding_position,
            }
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn focus_workspace(&mut self, idx: usize) -> eyre::Result<()> {
        // Every workspace change goes through here, whoever asked for it. Kept at debug:
        // cheap when off, and the first thing worth looking at when navigation misbehaves.
        tracing::debug!(
            "workspace change {} -> {}",
            self.focused_workspace_idx(),
            idx
        );

        // Take the borders down before anything else moves.
        //
        // Borders are their own floating windows, updated by a separate thread reacting
        // to events. The workspace change itself is fast, so the window underneath a
        // border is gone well before that thread hears about it, and the border of the
        // workspace being left hangs in mid-air over the new one until it catches up.
        //
        // Destroying them here is synchronous and on the same path as the change, so
        // the border cannot outlive its window. The command that asked for the change
        // sends a border refresh once it finishes, which draws the new one.
        if idx != self.focused_workspace_idx() {
            // TIMING: taking the borders down hops to the main thread and waits, once per
            // border. Grep marker: TIMING borders-down.
            let t = std::time::Instant::now();
            crate::border_manager::destroy_all_borders()?;
            let elapsed = t.elapsed();

            if elapsed.as_millis() >= 2 {
                tracing::warn!("TIMING borders-down took={}ms", elapsed.as_millis());
            }
        }

        {
            let workspaces = self.workspaces_mut();

            if workspaces.get(idx).is_none() {
                workspaces.resize(idx + 1, Workspace::default());
            }
            self.last_focused_workspace = Some(self.workspaces.focused_idx());
            self.workspaces.focus(idx);
        }

        Ok(())
    }

    pub fn load_focused_workspace(&mut self, mouse_follows_focus: bool) -> eyre::Result<()> {
        self.load_focused_workspace_inner(mouse_follows_focus, true)
    }

    /// Lay out the focused workspace without taking keyboard focus.
    ///
    /// The usual version ends by focusing whatever window the workspace has selected,
    /// which is right when the user asked for this -- switching workspace, moving a
    /// container. It is wrong when komorebi is only reacting: opening System Settings
    /// from a launcher gets it laid out here, and focusing the selected window then
    /// pulls focus off the window that just appeared, about 25ms after it did.
    pub fn load_focused_workspace_without_taking_focus(
        &mut self,
        mouse_follows_focus: bool,
    ) -> eyre::Result<()> {
        self.load_focused_workspace_inner(mouse_follows_focus, false)
    }

    #[tracing::instrument(skip(self))]
    fn load_focused_workspace_inner(
        &mut self,
        mouse_follows_focus: bool,
        take_focus: bool,
    ) -> eyre::Result<()> {
        // TIMING: this is the path between pressing a workspace key and seeing the
        // result. Each stage is timed separately because they cost very different
        // things: laying out the incoming workspace, focusing, and hiding the ones being
        // left are all Accessibility round trips to other applications, and only
        // measurement says which dominates. Grep marker: TIMING.
        let started = std::time::Instant::now();

        // One frame for the whole change, not one per window.
        //
        // The three stages below all move windows: the incoming workspace is placed, one
        // window is focused, and every other workspace is parked off-screen. Only the
        // first was batched, so the incoming windows arrived together and then the
        // outgoing ones left one at a time behind them. Held across all three, the screen
        // shows the old workspace, then the new one, and nothing in between.
        let screen = crate::skylight::hold_screen_still();

        let mut stage_layout = std::time::Duration::ZERO;
        let mut stage_focus = std::time::Duration::ZERO;

        let focused_idx = self.focused_workspace_idx();
        let monitor_id = self.id;
        let monitor_wp = self.wallpaper.clone();

        // Careful: this passes the monitor's own offset where update_workspace_globals
        // expects the *global* one, which it uses as the fallback in
        // `self.work_area_offset.or(offset)`. Both arguments being the same value
        // means there is no fallback left, so a global work area offset would be
        // dropped on this path while Monitor::update_focused_workspace -- handed the
        // global offset by the window manager -- still applied it. The two paths then
        // laid windows out a couple of points apart and every workspace focus bounced
        // them between the two, each bounce producing move and resize events.
        //
        // The monitor is now seeded with the global offset at config load, so this
        // reads the right value. Kept as-is rather than plumbing the global offset
        // through all ten call sites of this function.
        let offset = self.work_area_offset;
        self.update_workspace_globals(focused_idx, offset);

        // Position windows at their correct grid slots FIRST (they go from
        // off-screen straight to their final position, with no intermediate step).
        if let Some(workspace) = self.workspaces_mut().get_mut(focused_idx) {
            let t = std::time::Instant::now();
            workspace.update()?;
            stage_layout = t.elapsed();

            let t = std::time::Instant::now();

            for window in workspace.floating_windows_mut() {
                window.restore()?;
            }

            if let Some(container) = &mut workspace.monocle_container {
                container.restore()?;
                if take_focus && let Some(window) = container.focused_window() {
                    window.focus(mouse_follows_focus)?;
                }
            } else if matches!(workspace.layer, WorkspaceLayer::Tiling) {
                if take_focus
                    && let Some(container) = workspace.focused_container()
                    && let Some(window) = container.focused_window()
                {
                    window.focus(mouse_follows_focus)?;
                }
            } else if take_focus && let Some(window) = workspace.focused_floating_window() {
                window.focus(mouse_follows_focus)?;
            }

            stage_focus = t.elapsed();
        }

        // Every workspace being left, parked in one batch.
        //
        // One workspace at a time meant each waited for the one before it, so a single
        // slow application anywhere on the monitor held up all of them -- and it is always
        // the same application. Collected together, the cost is the slowest one rather
        // than the sum, and windows of the same application still go one after another
        // because that is grouped by process inside.
        let t = std::time::Instant::now();
        let hiding_position = self.window_hiding_position;
        let mut to_hide = Vec::new();

        for (i, workspace) in self.workspaces_mut().iter_mut().enumerate() {
            if i != focused_idx {
                to_hide.extend(workspace.windows_to_hide(None)?);
            }
        }

        let hidden_windows = to_hide.len();
        crate::workspace::hide_in_parallel(to_hide, hiding_position);
        let stage_hide = t.elapsed();

        // The screen has what it needs to show, and a wallpaper can take a while (it can
        // generate a theme), so it is put up after the screen is let go.
        drop(screen);

        if let Some(workspace) = self.workspaces_mut().get_mut(focused_idx) {
            workspace.apply_wallpaper(monitor_id, &monitor_wp)?;
        }

        tracing::warn!(
            "TIMING workspace-change total={}ms layout={}ms focus={}ms hide={}ms ({} windows hidden)",
            started.elapsed().as_millis(),
            stage_layout.as_millis(),
            stage_focus.as_millis(),
            stage_hide.as_millis(),
            hidden_windows
        );

        Ok(())
    }

    pub fn new_workspace_idx(&self) -> usize {
        self.workspaces().len()
    }

    #[tracing::instrument(skip(self))]
    pub fn move_container_to_workspace(
        &mut self,
        target_workspace_idx: usize,
        follow: bool,
        direction: Option<OperationDirection>,
    ) -> eyre::Result<()> {
        let workspace = self
            .focused_workspace_mut()
            .ok_or_eyre("there is no workspace")?;

        // if workspace.maximized_window().is_some() {
        //     eyre::bail!("cannot move native maximized window to another monitor or workspace");
        // }

        let foreground_hwnd = if !cfg!(test) {
            MacosApi::foreground_window_id().ok_or_eyre("no foreground window")?
        } else {
            0
        };

        let floating_window_index = workspace
            .floating_windows()
            .iter()
            .position(|w| w.id == foreground_hwnd);

        if let Some(idx) = floating_window_index {
            if let Some(window) = workspace.floating_windows_mut().remove(idx) {
                let workspaces = self.workspaces_mut();
                #[allow(clippy::option_if_let_else)]
                let target_workspace = match workspaces.get_mut(target_workspace_idx) {
                    None => {
                        workspaces.resize(target_workspace_idx + 1, Workspace::default());
                        workspaces.get_mut(target_workspace_idx).unwrap()
                    }
                    Some(workspace) => workspace,
                };

                target_workspace.floating_windows_mut().push_back(window);
                target_workspace.layer = WorkspaceLayer::Floating;
            }
        } else {
            let container = workspace
                .remove_focused_container()
                .ok_or_eyre("there is no container")?;

            let workspaces = self.workspaces_mut();

            #[allow(clippy::option_if_let_else)]
            let target_workspace = match workspaces.get_mut(target_workspace_idx) {
                None => {
                    workspaces.resize(target_workspace_idx + 1, Workspace::default());
                    workspaces.get_mut(target_workspace_idx).unwrap()
                }
                Some(workspace) => workspace,
            };

            if target_workspace.monocle_container.is_some() {
                for container in target_workspace.containers_mut() {
                    container.restore()?;
                }

                for window in target_workspace.floating_windows_mut() {
                    window.restore()?;
                }

                target_workspace.reintegrate_monocle_container()?;
            }

            target_workspace.layer = WorkspaceLayer::Tiling;

            if let Some(direction) = direction {
                self.add_container_with_direction(
                    container,
                    Some(target_workspace_idx),
                    direction,
                )?;
            } else {
                target_workspace.add_container_to_back(container);
            }
        }

        if follow {
            self.focus_workspace(target_workspace_idx)?;
        }

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    pub fn move_container_to_workspace1(
        &mut self,
        target_workspace_idx: usize,
        follow: bool,
        direction: Option<OperationDirection>,
    ) -> eyre::Result<()> {
        let workspace = self
            .focused_workspace_mut()
            .ok_or_eyre("there is no workspace")?;

        let container = workspace
            .remove_focused_container()
            .ok_or_eyre("there is no container")?;

        let workspaces = self.workspaces_mut();

        #[allow(clippy::option_if_let_else)]
        let target_workspace = match workspaces.get_mut(target_workspace_idx) {
            None => {
                workspaces.resize(target_workspace_idx + 1, Workspace::default());
                workspaces.get_mut(target_workspace_idx).unwrap()
            }
            Some(workspace) => workspace,
        };

        if target_workspace.monocle_container.is_some() {
            for container in target_workspace.containers_mut() {
                container.restore()?;
            }

            target_workspace.reintegrate_monocle_container()?;
        }

        if let Some(direction) = direction {
            self.add_container_with_direction(container, Some(target_workspace_idx), direction)?;
        } else {
            target_workspace.add_container_to_back(container);
        }

        if follow {
            self.focus_workspace(target_workspace_idx)?;
        }

        Ok(())
    }

    /// Adds a container to this `Monitor` using the move direction to calculate if the container
    /// should be added in front of all containers, in the back or in place of the focused
    /// container, moving the rest along. The move direction should be from the origin monitor
    /// towards the target monitor or from the origin workspace towards the target workspace.
    pub fn add_container_with_direction(
        &mut self,
        container: Container,
        workspace_idx: Option<usize>,
        direction: OperationDirection,
    ) -> eyre::Result<()> {
        let workspace = if let Some(idx) = workspace_idx {
            self.workspaces_mut()
                .get_mut(idx)
                .ok_or_eyre(format!("there is no workspace at index {}", idx))?
        } else {
            self.focused_workspace_mut()
                .ok_or_eyre("there is no workspace")?
        };

        match direction {
            OperationDirection::Left => {
                // insert the container into the workspace on the monitor at the back (or rightmost position)
                // if we are moving across a boundary to the left (back = right side of the target)
                match workspace.layout {
                    Layout::Default(layout) => match layout {
                        DefaultLayout::RightMainVerticalStack => {
                            workspace.add_container_to_front(container);
                        }
                        DefaultLayout::UltrawideVerticalStack => {
                            if workspace.containers().len() == 1 {
                                workspace.insert_container_at_idx(0, container);
                            } else {
                                workspace.add_container_to_back(container);
                            }
                        }
                        _ => {
                            workspace.add_container_to_back(container);
                        }
                    },
                }
            }
            OperationDirection::Right => {
                // insert the container into the workspace on the monitor at the front (or leftmost position)
                // if we are moving across a boundary to the right (front = left side of the target)
                match workspace.layout {
                    Layout::Default(layout) => {
                        let target_index = layout.leftmost_index(workspace.containers().len());

                        match layout {
                            DefaultLayout::RightMainVerticalStack
                            | DefaultLayout::UltrawideVerticalStack => {
                                if workspace.containers().len() == 1 {
                                    workspace.add_container_to_back(container);
                                } else {
                                    workspace.insert_container_at_idx(target_index, container);
                                }
                            }
                            _ => {
                                workspace.insert_container_at_idx(target_index, container);
                            }
                        }
                    }
                }
            }
            OperationDirection::Up | OperationDirection::Down => {
                // insert the container into the workspace on the monitor at the position
                // where the currently focused container on that workspace is
                workspace.insert_container_at_idx(workspace.focused_container_idx(), container);
            }
        };

        Ok(())
    }

    pub fn update_workspaces_globals(&mut self, offset: Option<Rect>) {
        let container_padding = self
            .container_padding
            .or(Some(DEFAULT_CONTAINER_PADDING.load(Ordering::SeqCst)));
        let workspace_padding = self
            .workspace_padding
            .or(Some(DEFAULT_WORKSPACE_PADDING.load(Ordering::SeqCst)));
        let (border_width, border_offset) = (0, 0);
        let work_area = self.work_area_size;
        let work_area_offset = self.work_area_offset.or(offset);
        let window_based_work_area_offset = self.window_based_work_area_offset;
        let window_based_work_area_offset_limit = self.window_based_work_area_offset_limit;
        let floating_layer_behaviour = self.floating_layer_behaviour;
        let window_hiding_position = self.window_hiding_position;

        for workspace in self.workspaces_mut() {
            workspace.globals = WorkspaceGlobals {
                container_padding,
                workspace_padding,
                border_width,
                border_offset,
                work_area,
                work_area_offset,
                window_based_work_area_offset,
                window_based_work_area_offset_limit,
                floating_layer_behaviour,
                window_hiding_position,
            }
        }
    }

    pub fn remove_workspace_by_idx(&mut self, idx: usize) -> Option<Workspace> {
        if idx < self.workspaces().len() {
            return self.workspaces_mut().remove(idx);
        }

        if idx == 0 {
            self.workspaces_mut().push_back(Workspace::default());
        } else {
            self.focus_workspace(idx.saturating_sub(1)).ok()?;
        };

        None
    }

    pub fn add_container(
        &mut self,
        container: Container,
        workspace_idx: Option<usize>,
    ) -> eyre::Result<()> {
        let workspace = if let Some(idx) = workspace_idx {
            self.workspaces_mut()
                .get_mut(idx)
                .ok_or_eyre(format!("there is no workspace at index {}", idx))?
        } else {
            self.focused_workspace_mut()
                .ok_or_eyre("there is no workspace")?
        };

        workspace.add_container_to_back(container);

        Ok(())
    }

    pub fn remove_workspaces(&mut self) -> VecDeque<Workspace> {
        self.workspaces_mut().drain(..).collect()
    }

    /// Make sure this monitor has at least `ensure_count` workspaces, creating any that
    /// are missing.
    ///
    /// A workspace created here inherits the layout of the last one that already exists,
    /// rather than the code's own default of BSP.
    ///
    /// The default was doing real damage. A configuration that defines five Grid
    /// workspaces says plainly what the user wants their windows to look like, but the
    /// sixth and beyond -- created on demand, by a session restore or by navigating to a
    /// number that has never been used -- arrived as BSP. BSP halves the space again with
    /// every window, so four windows on a 3008-point display came out 1500, 1500, 748 and
    /// 748 wide instead of four even columns. Applications that will not shrink below a
    /// width of their own (WhatsApp 970, Música 980) then genuinely did not fit, the
    /// relocation logic moved them off to the next workspace, and since this happened on
    /// the last workspace there was nowhere left to send them. Three separate complaints
    /// -- "it says it does not fit when it plainly does", windows piling up on workspace
    /// 9, and a window that seemed to vanish -- were all this one line.
    pub fn ensure_workspace_count(&mut self, ensure_count: usize) {
        if self.workspaces().len() >= ensure_count {
            return;
        }

        let mut template = Workspace::default();

        if let Some(last) = self.workspaces().back() {
            template.layout = last.layout.clone();
            template.layout_options = last.layout_options;
            template.layout_flip = last.layout_flip;
        }

        self.workspaces_mut().resize(ensure_count, template);
    }

    /// Reduce this monitor to `count` workspaces, keeping every window.
    ///
    /// The counterpart to [`Self::ensure_workspace_count`], which only ever grows. Without
    /// it, a workspace created on demand -- by a session restore naming a number the
    /// configuration does not define -- outlived the configuration that was supposed to
    /// govern it, and kept reappearing on every start.
    ///
    /// Windows found beyond the limit are not discarded: they move to the last workspace
    /// that survives. Dropping them would lose them for good, and a workspace the user
    /// can no longer reach is exactly how they went missing in the first place.
    pub fn trim_workspace_count(&mut self, count: usize) {
        if count == 0 || self.workspaces().len() <= count {
            return;
        }

        let mut rescued = Vec::new();

        while self.workspaces().len() > count {
            if let Some(mut workspace) = self.workspaces_mut().pop_back() {
                rescued.extend(workspace.containers_mut().drain(..));
            }
        }

        if !rescued.is_empty()
            && let Some(last) = self.workspaces_mut().get_mut(count - 1)
        {
            tracing::warn!(
                "trimming to {count} workspaces; moving {} container(s) to workspace {count}",
                rescued.len()
            );

            for container in rescued {
                last.containers_mut().push_back(container);
            }
        }

        let focused = self.focused_workspace_idx();

        if focused >= count {
            self.workspaces.focus(count - 1);
        }
    }

    pub fn focused_workspace_name(&self) -> Option<String> {
        self.focused_workspace()
            .map(|w| w.name.clone())
            .unwrap_or(None)
    }

    pub fn focused_workspace_layout(&self) -> Option<Layout> {
        self.focused_workspace().and_then(|workspace| {
            if workspace.tile {
                Some(workspace.layout.clone())
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_add_container() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        // Add container to the default workspace
        m.add_container(Container::default(), Some(0)).unwrap();

        // Should contain a container in the current focused workspace
        let workspace = m.focused_workspace_mut().unwrap();
        assert_eq!(workspace.containers().len(), 1);
    }

    #[test]
    fn test_remove_workspace_by_idx() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        let new_workspace_index = m.new_workspace_idx();
        assert_eq!(new_workspace_index, 1);

        // Create workspace 2
        m.focus_workspace(new_workspace_index).unwrap();

        // Should have 2 workspaces
        assert_eq!(m.workspaces().len(), 2);

        // Create workspace 3
        m.focus_workspace(new_workspace_index + 1).unwrap();

        // Should have 3 workspaces
        assert_eq!(m.workspaces().len(), 3);

        // Remove workspace 1
        m.remove_workspace_by_idx(1);

        // Should have only 2 workspaces
        assert_eq!(m.workspaces().len(), 2);
    }

    #[test]
    fn test_remove_workspaces() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        let new_workspace_index = m.new_workspace_idx();
        assert_eq!(new_workspace_index, 1);

        // Create workspace 2
        m.focus_workspace(new_workspace_index).unwrap();

        // Should have 2 workspaces
        assert_eq!(m.workspaces().len(), 2);

        // Create workspace 3
        m.focus_workspace(new_workspace_index + 1).unwrap();

        // Should have 3 workspaces
        assert_eq!(m.workspaces().len(), 3);

        // Remove all workspaces
        m.remove_workspaces();

        // All workspaces should be removed
        assert_eq!(m.workspaces().len(), 0);
    }

    #[test]
    fn test_remove_nonexistent_workspace() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        // Try to remove a workspace that doesn't exist
        let removed_workspace = m.remove_workspace_by_idx(1);

        // Should return None since there is no workspace at index 1
        assert!(removed_workspace.is_none());
    }

    #[test]
    fn test_focus_workspace() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        let new_workspace_index = m.new_workspace_idx();
        assert_eq!(new_workspace_index, 1);

        // Focus workspace 2
        m.focus_workspace(new_workspace_index).unwrap();

        // Should have 2 workspaces
        assert_eq!(m.workspaces().len(), 2);

        // Should be focused on workspace 2
        assert_eq!(m.focused_workspace_idx(), 1);
    }

    #[test]
    fn test_new_workspace_idx() {
        let m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        let new_workspace_index = m.new_workspace_idx();

        // Should be the last workspace index: 1
        assert_eq!(new_workspace_index, 1);
    }

    #[test]
    fn test_move_container_to_workspace() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        let new_workspace_index = m.new_workspace_idx();
        assert_eq!(new_workspace_index, 1);

        {
            // Create workspace 1 and add 3 containers
            let workspace = m.focused_workspace_mut().unwrap();
            for _ in 0..3 {
                let container = Container::default();
                workspace.add_container_to_back(container);
            }

            // Should have 3 containers in workspace 1
            assert_eq!(m.focused_workspace().unwrap().containers().len(), 3);
        }

        // Create and focus workspace 2
        m.focus_workspace(new_workspace_index).unwrap();

        // Focus workspace 1
        m.focus_workspace(0).unwrap();

        // Move container to workspace 2
        m.move_container_to_workspace(1, true, None).unwrap();

        // Should be focused on workspace 2
        assert_eq!(m.focused_workspace_idx(), 1);

        // Workspace 2 should have 1 container now
        assert_eq!(m.focused_workspace().unwrap().containers().len(), 1);

        // Move to workspace 1
        m.focus_workspace(0).unwrap();

        // Workspace 1 should have 2 containers
        assert_eq!(m.focused_workspace().unwrap().containers().len(), 2);

        // Move a another container from workspace 1 to workspace 2 without following
        m.move_container_to_workspace(1, false, None).unwrap();

        // Should have 1 container
        assert_eq!(m.focused_workspace().unwrap().containers().len(), 1);

        // Should still be focused on workspace 1
        assert_eq!(m.focused_workspace_idx(), 0);

        // Switch to workspace 2
        m.focus_workspace(1).unwrap();

        // Workspace 2 should now have 2 containers
        assert_eq!(m.focused_workspace().unwrap().containers().len(), 2);
    }

    #[test]
    fn test_move_container_to_nonexistent_workspace() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        {
            // Create workspace 1 and add 3 containers
            let workspace = m.focused_workspace_mut().unwrap();
            for _ in 0..3 {
                let container = Container::default();
                workspace.add_container_to_back(container);
            }

            // Should have 3 containers in workspace 1
            assert_eq!(m.focused_workspace().unwrap().containers().len(), 3);
        }

        // Should only have 1 workspace
        assert_eq!(m.workspaces().len(), 1);

        // Try to move a container to a workspace that doesn't exist
        m.move_container_to_workspace(8, true, None).unwrap();

        // Should have 9 workspaces now
        assert_eq!(m.workspaces().len(), 9);

        // Should be focused on workspace 8
        assert_eq!(m.focused_workspace_idx(), 8);

        // Should have 1 container in workspace 8
        assert_eq!(m.focused_workspace().unwrap().containers().len(), 1);
    }

    #[test]
    fn test_ensure_workspace_count_workspace_contains_two_workspaces() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        // Create and focus another workspace
        let new_workspace_index = m.new_workspace_idx();
        m.focus_workspace(new_workspace_index).unwrap();

        // Should have 2 workspaces now
        assert_eq!(m.workspaces().len(), 2, "Monitor should have 2 workspaces");

        // Ensure the monitor has at least 5 workspaces
        m.ensure_workspace_count(5);

        // Monitor should have 5 workspaces
        assert_eq!(m.workspaces().len(), 5, "Monitor should have 5 workspaces");
    }

    #[test]
    fn test_ensure_workspace_count_only_default_workspace() {
        let mut m = Monitor::new(
            0,
            Rect::default(),
            Rect::default(),
            "TestDevice",
            "TestDeviceId",
        );

        // Ensure the monitor has at least 5 workspaces
        m.ensure_workspace_count(5);

        // Monitor should have 5 workspaces
        assert_eq!(m.workspaces().len(), 5, "Monitor should have 5 workspaces");

        // Try to call the ensure workspace count again to ensure it doesn't change
        m.ensure_workspace_count(3);
        assert_eq!(m.workspaces().len(), 5, "Monitor should have 5 workspaces");
    }
}
