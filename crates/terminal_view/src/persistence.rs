use anyhow::Result;
use async_recursion::async_recursion;
use collections::HashSet;
use futures::future::join_all;
use gpui::{AsyncWindowContext, Axis, Entity, Task, WeakEntity};
use project::Project;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use ui::{App, Context, Window};
use util::ResultExt as _;

use db::{
    query,
    sqlez::{domain::Domain, statement::Statement, thread_safe_connection::ThreadSafeConnection},
    sqlez_macros::sql,
};
use workspace::{
    ItemHandle, ItemId, Member, Pane, PaneAxis, PaneGroup, SerializableItem as _, Workspace,
    WorkspaceDb, WorkspaceId,
};

use crate::{
    TerminalView,
    terminal_panel::{TerminalGroup, TerminalGroupId, TerminalPanel, new_terminal_pane},
};

pub(crate) fn serialize_terminal_panel(
    terminal_panel: &TerminalPanel,
    cx: &App,
) -> SerializedTerminalPanel {
    let active_group_ix = terminal_panel
        .active_group_ix
        .min(terminal_panel.groups.len().saturating_sub(1));
    let mut pages = Vec::new();
    let mut active_page = 0;
    for (ix, group) in terminal_panel.groups.iter().enumerate() {
        let Some(serialized) =
            serialize_pane_group(&group.group, &group.active_pane, cx)
        else {
            continue;
        };
        if ix == active_group_ix {
            active_page = pages.len();
        }
        pages.push(serialized);
    }
    let items = match pages.get(active_page).cloned() {
        Some(page) => SerializedItems::WithSplits(page),
        None => SerializedItems::NoSplits(Vec::new()),
    };
    SerializedTerminalPanel {
        items,
        active_item_id: None,
        pages,
        active_page,
    }
}

pub(crate) fn serialize_pane_group(
    pane_group: &PaneGroup,
    active_pane: &Entity<Pane>,
    cx: &App,
) -> Option<SerializedPaneGroup> {
    build_serialized_pane_group(&pane_group.root, active_pane, cx)
}

fn build_serialized_pane_group(
    pane_group: &Member,
    active_pane: &Entity<Pane>,
    cx: &App,
) -> Option<SerializedPaneGroup> {
    match pane_group {
        Member::Axis(PaneAxis {
            axis,
            members,
            flexes,
            bounding_boxes: _,
        }) => {
            let original_flexes = flexes.lock().clone();
            let mut children = Vec::new();
            let mut child_flexes = Vec::new();
            for (ix, member) in members.iter().enumerate() {
                if let Some(serialized) =
                    build_serialized_pane_group(member, active_pane, cx)
                {
                    let flex = original_flexes.get(ix).copied().unwrap_or(1.0);
                    children.push(serialized);
                    child_flexes.push(if flex.is_finite() && flex > 0.0 {
                        flex
                    } else {
                        0.0
                    });
                }
            }
            match children.len() {
                0 => None,
                1 => children.into_iter().next(),
                _ => {
                    let sum: f32 = child_flexes.iter().sum();
                    let normalized = if sum > 0.0 {
                        let scale = children.len() as f32 / sum;
                        child_flexes.into_iter().map(|flex| flex * scale).collect()
                    } else {
                        vec![1.0; children.len()]
                    };
                    Some(SerializedPaneGroup::Group {
                        axis: SerializedAxis(*axis),
                        children,
                        flexes: Some(normalized),
                    })
                }
            }
        }
        Member::Pane(pane_handle) => {
            serialize_pane(pane_handle, pane_handle == active_pane, cx)
                .map(SerializedPaneGroup::Pane)
        }
    }
}

fn serialize_pane(pane: &Entity<Pane>, active: bool, cx: &App) -> Option<SerializedPane> {
    let mut items_to_serialize = HashSet::default();
    let pane_ref = pane.read(cx);
    let children = pane_ref
        .items()
        .filter_map(|item| {
            let terminal_view = item.act_as::<TerminalView>(cx)?;
            if terminal_view.read(cx).terminal().read(cx).task().is_some() {
                None
            } else {
                let id = item.item_id().as_u64();
                items_to_serialize.insert(id);
                Some(id)
            }
        })
        .collect::<Vec<_>>();
    if children.is_empty() {
        return None;
    }
    let active_item = pane_ref
        .active_item()
        .map(|item| item.item_id().as_u64())
        .filter(|active_id| items_to_serialize.contains(active_id));

    Some(SerializedPane {
        active,
        children,
        active_item,
        pinned_count: 0,
    })
}

pub(crate) fn deserialize_terminal_panel(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    database_id: WorkspaceId,
    serialized_panel: SerializedTerminalPanel,
    terminal_panel: WeakEntity<TerminalPanel>,
    window: &mut Window,
    cx: &mut App,
) -> Task<anyhow::Result<usize>> {
    window.spawn(cx, async move |cx| {
        match &serialized_panel.items {
            SerializedItems::NoSplits(item_ids) => {
                let items = deserialize_terminal_views(
                    database_id,
                    project.clone(),
                    workspace.clone(),
                    item_ids.as_slice(),
                    cx,
                )
                .await;
                if items.is_empty() {
                    return Ok(0);
                }
                let active_item_id = serialized_panel.active_item_id;
                let mut restored_groups = Vec::new();
                let mut restored_active_gix = None;
                for item in items {
                    let item_id = item.item_id().as_u64();
                    let Some(pane) = restore_pane_with_items(
                        workspace.clone(),
                        project.clone(),
                        terminal_panel.clone(),
                        vec![item],
                        None,
                        cx,
                    )
                    .await
                    else {
                        continue;
                    };
                    if active_item_id == Some(item_id) {
                        restored_active_gix = Some(restored_groups.len());
                    }
                    restored_groups.push(TerminalGroup {
                        id: TerminalGroupId::next(),
                        group: PaneGroup::new(pane.clone()),
                        active_pane: pane,
                    });
                }
                if restored_groups.is_empty() {
                    return Ok(0);
                }
                let restored_active_gix = restored_active_gix
                    .unwrap_or(0)
                    .min(restored_groups.len() - 1);
                let restored_items = terminal_panel.update_in(
                    cx,
                    |panel, window, cx| {
                        apply_restored_groups(
                            panel,
                            restored_groups,
                            restored_active_gix,
                            window,
                            cx,
                        )
                    },
                )?;
                Ok(restored_items)
            }
            SerializedItems::WithSplits(_serialized_pane_group)
                if !serialized_panel.pages.is_empty() =>
            {
                let pages = &serialized_panel.pages;
                let target_active_page = serialized_panel.active_page.min(pages.len() - 1);
                let mut restored_groups = Vec::new();
                let mut restored_active_gix = None;
                for (page_ix, serialized_page) in pages.iter().enumerate() {
                    let Some(page) = deserialize_serialized_page(
                        workspace.clone(),
                        project.clone(),
                        terminal_panel.clone(),
                        database_id,
                        serialized_page,
                        cx,
                    )
                    .await
                    else {
                        continue;
                    };
                    let page_start = restored_groups.len();
                    if page_ix == target_active_page {
                        restored_active_gix = Some(page_start + page.active_offset);
                    }
                    restored_groups.extend(page.groups);
                }
                if restored_groups.is_empty() {
                    return Ok(0);
                }
                let restored_active_gix = restored_active_gix
                    .unwrap_or(0)
                    .min(restored_groups.len() - 1);
                let restored_items = terminal_panel.update_in(
                    cx,
                    |panel, window, cx| {
                        apply_restored_groups(
                            panel,
                            restored_groups,
                            restored_active_gix,
                            window,
                            cx,
                        )
                    },
                )?;
                Ok(restored_items)
            }
            SerializedItems::WithSplits(serialized_pane_group) => {
                let Some(page) = deserialize_serialized_page(
                    workspace,
                    project,
                    terminal_panel.clone(),
                    database_id,
                    serialized_pane_group,
                    cx,
                )
                .await
                else {
                    return Ok(0);
                };
                let RestoredPage {
                    groups,
                    active_offset,
                } = page;
                let active_gix = active_offset.min(groups.len() - 1);
                let restored_items = terminal_panel.update_in(
                    cx,
                    |panel, window, cx| {
                        apply_restored_groups(panel, groups, active_gix, window, cx)
                    },
                )?;
                Ok(restored_items)
            }
        }
    })
}

struct RestoredPaneGroup {
    member: Option<Member>,
    active_pane: Option<Entity<Pane>>,
    panes: Vec<Entity<Pane>>,
}

struct RestoredPage {
    groups: Vec<TerminalGroup>,
    active_offset: usize,
}

fn apply_restored_groups(
    panel: &mut TerminalPanel,
    restored_groups: Vec<TerminalGroup>,
    restored_active_gix: usize,
    window: &mut Window,
    cx: &mut Context<TerminalPanel>,
) -> usize {
    if restored_groups.is_empty() {
        return 0;
    }
    let focused_interim_pane = panel
        .groups
        .iter()
        .flat_map(|group| group.group.panes())
        .filter(|pane| pane.read(cx).items_len() > 0)
        .find(|pane| pane.read(cx).has_focus(window, cx))
        .cloned();
    let reserved_initial_pane = panel.reserved_initial_pane;
    let existing_groups = std::mem::take(&mut panel.groups);
    let interim_groups = existing_groups
        .into_iter()
        .filter(|group| {
            group
                .group
                .panes()
                .iter()
                .any(|pane| {
                    pane.read(cx).items_len() > 0
                        || reserved_initial_pane == Some(pane.entity_id())
                })
        })
        .collect::<Vec<_>>();
    let reservation_still_present = reserved_initial_pane.is_some_and(|pane_id| {
        interim_groups.iter().any(|group| {
            group
                .group
                .panes()
                .iter()
                .any(|pane| pane.entity_id() == pane_id)
        })
    });
    let restored_items = restored_groups
        .iter()
        .flat_map(|group| group.group.panes())
        .map(|pane| pane.read(cx).items_len())
        .sum::<usize>();
    let restored_active_gix = restored_active_gix.min(restored_groups.len() - 1);
    let mut groups = restored_groups;
    groups.extend(interim_groups);
    panel.groups = groups;
    if !reservation_still_present {
        panel.clear_reserved_initial_pane();
    }

    let focused_gix = focused_interim_pane.as_ref().and_then(|focused| {
        panel.groups.iter().position(|group| {
            group
                .group
                .panes()
                .iter()
                .any(|pane| pane.entity_id() == focused.entity_id())
        })
    });
    if let (Some(gix), Some(focused)) = (focused_gix, focused_interim_pane) {
        panel.groups[gix].active_pane = focused;
        panel.active_group_ix = gix;
    } else {
        panel.active_group_ix = restored_active_gix;
    }
    restored_items
}

async fn restore_pane_with_items(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    panel: WeakEntity<TerminalPanel>,
    items: Vec<Entity<TerminalView>>,
    active_item: Option<u64>,
    cx: &mut AsyncWindowContext,
) -> Option<Entity<Pane>> {
    let active_ix = active_item.and_then(|active_item| {
        items
            .iter()
            .position(|item| item.item_id().as_u64() == active_item)
    });
    panel
        .update_in(cx, |panel, window, cx| {
            let pane = new_terminal_pane(
                workspace.clone(),
                project.clone(),
                panel.is_zoomed,
                window,
                cx,
            );
            pane.update(cx, |pane, cx| {
                for item in items {
                    pane.add_item(Box::new(item), false, false, None, window, cx);
                }
                if let Some(active_ix) = active_ix {
                    pane.activate_item(active_ix, false, false, window, cx);
                }
            });
            pane
        })
        .log_err()
}

async fn deserialize_serialized_page(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    panel: WeakEntity<TerminalPanel>,
    workspace_id: WorkspaceId,
    serialized: &SerializedPaneGroup,
    cx: &mut AsyncWindowContext,
) -> Option<RestoredPage> {
    let restored = deserialize_pane_group(
        workspace,
        project,
        panel,
        workspace_id,
        serialized,
        cx,
    )
    .await?;
    if let Some(member) = restored.member {
        let group = PaneGroup::with_root(member);
        let active_pane = restored
            .active_pane
            .filter(|active_pane| {
                group
                    .panes()
                    .iter()
                    .any(|pane| pane.entity_id() == active_pane.entity_id())
            })
            .unwrap_or_else(|| group.first_pane());
        Some(RestoredPage {
            groups: vec![TerminalGroup {
                id: TerminalGroupId::next(),
                group,
                active_pane,
            }],
            active_offset: 0,
        })
    } else {
        if restored.panes.is_empty() {
            return None;
        }
        let active_pane_id = restored.active_pane.map(|pane| pane.entity_id());
        let mut active_offset = 0;
        let mut groups = Vec::with_capacity(restored.panes.len());
        for pane in restored.panes {
            if active_pane_id == Some(pane.entity_id()) {
                active_offset = groups.len();
            }
            groups.push(TerminalGroup {
                id: TerminalGroupId::next(),
                group: PaneGroup::new(pane.clone()),
                active_pane: pane,
            });
        }
        Some(RestoredPage {
            groups,
            active_offset,
        })
    }
}

#[async_recursion(?Send)]
async fn deserialize_pane_group(
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    panel: WeakEntity<TerminalPanel>,
    workspace_id: WorkspaceId,
    serialized: &SerializedPaneGroup,
    cx: &mut AsyncWindowContext,
) -> Option<RestoredPaneGroup> {
    match serialized {
        SerializedPaneGroup::Group {
            axis,
            flexes,
            children,
        } => {
            let mut child_results = Vec::new();
            for child in children {
                if let Some(result) = deserialize_pane_group(
                    workspace.clone(),
                    project.clone(),
                    panel.clone(),
                    workspace_id,
                    child,
                    cx,
                )
                .await
                {
                    child_results.push(result);
                }
            }
            if child_results.is_empty() {
                return None;
            }
            let active_pane = child_results
                .iter()
                .find_map(|child| child.active_pane.clone());
            let panes = child_results
                .iter()
                .flat_map(|child| child.panes.iter().cloned())
                .collect::<Vec<_>>();
            let all_single_members =
                child_results.iter().all(|child| child.member.is_some());
            let member = if all_single_members {
                let mut members = child_results
                    .into_iter()
                    .filter_map(|child| child.member)
                    .collect::<Vec<_>>();
                if members.len() == 1 {
                    Some(members.remove(0))
                } else {
                    Some(Member::Axis(PaneAxis::load(
                        axis.0,
                        members,
                        flexes.clone(),
                    )))
                }
            } else {
                None
            };
            Some(RestoredPaneGroup {
                member,
                active_pane,
                panes,
            })
        }
        SerializedPaneGroup::Pane(serialized_pane) => {
            let items = deserialize_terminal_views(
                workspace_id,
                project.clone(),
                workspace.clone(),
                serialized_pane.children.as_slice(),
                cx,
            )
            .await;
            if items.is_empty() {
                return None;
            }
            let active_item = serialized_pane.active_item;
            if items.len() == 1 {
                let pane = restore_pane_with_items(
                    workspace,
                    project,
                    panel,
                    items,
                    active_item,
                    cx,
                )
                .await?;
                Some(RestoredPaneGroup {
                    member: Some(Member::Pane(pane.clone())),
                    active_pane: serialized_pane.active.then_some(pane.clone()),
                    panes: vec![pane],
                })
            } else {
                let mut panes = Vec::new();
                let mut active_pane = None;
                for item in items {
                    let item_id = item.item_id().as_u64();
                    let Some(pane) = restore_pane_with_items(
                        workspace.clone(),
                        project.clone(),
                        panel.clone(),
                        vec![item],
                        None,
                        cx,
                    )
                    .await
                    else {
                        continue;
                    };
                    if active_pane.is_none()
                        && (Some(item_id) == active_item
                            || (active_item.is_none() && serialized_pane.active))
                    {
                        active_pane = Some(pane.clone());
                    }
                    panes.push(pane);
                }
                if panes.is_empty() {
                    None
                } else {
                    Some(RestoredPaneGroup {
                        member: None,
                        active_pane,
                        panes,
                    })
                }
            }
        }
    }
}

fn deserialize_terminal_views(
    workspace_id: WorkspaceId,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    item_ids: &[u64],
    cx: &mut AsyncWindowContext,
) -> impl Future<Output = Vec<Entity<TerminalView>>> + use<> {
    let deserialized_items = join_all(item_ids.iter().filter_map(|item_id| {
        cx.update(|window, cx| {
            TerminalView::deserialize(
                project.clone(),
                workspace.clone(),
                workspace_id,
                *item_id,
                window,
                cx,
            )
        })
        .ok()
    }));
    async move {
        deserialized_items
            .await
            .into_iter()
            .filter_map(|item| item.log_err())
            .collect()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SerializedTerminalPanel {
    pub items: SerializedItems,
    // A deprecated field, kept for backwards compatibility for the code before terminal splits were introduced.
    pub active_item_id: Option<u64>,
    #[serde(default)]
    pub pages: Vec<SerializedPaneGroup>,
    #[serde(default)]
    pub active_page: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum SerializedItems {
    // The data stored before terminal splits were introduced.
    NoSplits(Vec<u64>),
    WithSplits(SerializedPaneGroup),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum SerializedPaneGroup {
    Pane(SerializedPane),
    Group {
        axis: SerializedAxis,
        flexes: Option<Vec<f32>>,
        children: Vec<SerializedPaneGroup>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SerializedPane {
    pub active: bool,
    pub children: Vec<u64>,
    pub active_item: Option<u64>,
    #[serde(default)]
    pub pinned_count: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct SerializedAxis(pub Axis);

impl Serialize for SerializedAxis {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0 {
            Axis::Horizontal => serializer.serialize_str("horizontal"),
            Axis::Vertical => serializer.serialize_str("vertical"),
        }
    }
}

impl<'de> Deserialize<'de> for SerializedAxis {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "horizontal" => Ok(SerializedAxis(Axis::Horizontal)),
            "vertical" => Ok(SerializedAxis(Axis::Vertical)),
            invalid => Err(serde::de::Error::custom(format!(
                "Invalid axis value: '{invalid}'"
            ))),
        }
    }
}

pub struct TerminalDb(ThreadSafeConnection);

impl Domain for TerminalDb {
    const NAME: &str = stringify!(TerminalDb);

    const MIGRATIONS: &[&str] = &[
        sql!(
            CREATE TABLE terminals (
                workspace_id INTEGER,
                item_id INTEGER UNIQUE,
                working_directory BLOB,
                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        ),
        // Remove the unique constraint on the item_id table
        // SQLite doesn't have a way of doing this automatically, so
        // we have to do this silly copying.
        sql!(
            CREATE TABLE terminals2 (
                workspace_id INTEGER,
                item_id INTEGER,
                working_directory BLOB,
                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;

            INSERT INTO terminals2 (workspace_id, item_id, working_directory)
            SELECT workspace_id, item_id, working_directory FROM terminals;

            DROP TABLE terminals;

            ALTER TABLE terminals2 RENAME TO terminals;
        ),
        sql! (
            ALTER TABLE terminals ADD COLUMN working_directory_path TEXT;
            UPDATE terminals SET working_directory_path = CAST(working_directory AS TEXT);
        ),
        sql! (
            ALTER TABLE terminals ADD COLUMN custom_title TEXT;
        ),
    ];
}

db::static_connection!(TerminalDb, [WorkspaceDb]);

impl TerminalDb {
    query! {
       pub async fn update_workspace_id(
            new_id: WorkspaceId,
            old_id: WorkspaceId,
            item_id: ItemId
        ) -> Result<()> {
            UPDATE terminals
            SET workspace_id = ?
            WHERE workspace_id = ? AND item_id = ?
        }
    }

    pub async fn save_working_directory(
        &self,
        item_id: ItemId,
        workspace_id: WorkspaceId,
        working_directory: PathBuf,
    ) -> Result<()> {
        log::debug!(
            "Saving working directory {working_directory:?} for item {item_id} in workspace {workspace_id:?}"
        );
        let query =
            "INSERT INTO terminals(item_id, workspace_id, working_directory, working_directory_path)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT DO UPDATE SET
                item_id = ?1,
                workspace_id = ?2,
                working_directory = ?3,
                working_directory_path = ?4"
        ;
        self.write(move |conn| {
            let mut statement = Statement::prepare(conn, query)?;
            let mut next_index = statement.bind(&item_id, 1)?;
            next_index = statement.bind(&workspace_id, next_index)?;
            next_index = statement.bind(&working_directory, next_index)?;
            statement.bind(
                &working_directory.to_string_lossy().into_owned(),
                next_index,
            )?;
            statement.exec()
        })
        .await
    }

    query! {
        pub fn get_working_directory(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
            SELECT working_directory
            FROM terminals
            WHERE item_id = ? AND workspace_id = ?
        }
    }

    pub async fn save_custom_title(
        &self,
        item_id: ItemId,
        workspace_id: WorkspaceId,
        custom_title: Option<String>,
    ) -> Result<()> {
        log::debug!(
            "Saving custom title {:?} for item {} in workspace {:?}",
            custom_title,
            item_id,
            workspace_id
        );
        self.write(move |conn| {
            let query = "INSERT INTO terminals (item_id, workspace_id, custom_title)
                VALUES (?1, ?2, ?3)
                ON CONFLICT (workspace_id, item_id) DO UPDATE SET
                    custom_title = excluded.custom_title";
            let mut statement = Statement::prepare(conn, query)?;
            let mut next_index = statement.bind(&item_id, 1)?;
            next_index = statement.bind(&workspace_id, next_index)?;
            statement.bind(&custom_title, next_index)?;
            statement.exec()
        })
        .await
    }

    query! {
        pub fn get_custom_title(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<String>> {
            SELECT custom_title
            FROM terminals
            WHERE item_id = ? AND workspace_id = ?
        }
    }
}
