//! Command palette tree (`F1` / `Ctrl+Opt+P`), matching druk's `src/app/commands.ts`.

use crate::app::keymap::Keymap;
use crate::app::keys::Overrides;
use crate::core::keybindings::alt_label;
use crate::types::{Action, CommandAction, CommandItem, IconTheme, Theme, AUTO_ICONS, NO_ICONS};

fn alt(s: &str) -> String {
    s.replace("{ALT}", alt_label())
}

fn leaf(label: &str, action: Action, default_hint: Option<&str>, ov: &Overrides) -> CommandItem {
    let hint = match ov.rebound(action.id()) {
        Some(custom) => (!custom.is_empty()).then_some(custom),
        None => default_hint.map(alt),
    };
    CommandItem { label: label.to_string(), hint, checked: false, action: CommandAction::Run(action) }
}

fn group(label: &str, children: Vec<CommandItem>) -> CommandItem {
    CommandItem {
        label: label.to_string(),
        hint: None,
        checked: false,
        action: CommandAction::Children(children),
    }
}

/// Build the full hierarchical command palette tree with effective keybinding hints.
pub fn build_commands(
    keymap: &Keymap,
    custom_bindings: &std::collections::BTreeMap<String, String>,
    themes: &[Theme],
    active_theme: &str,
    icon_themes: &[IconTheme],
    active_icon_theme: &str,
) -> Vec<CommandItem> {
    let ov = Overrides::new(keymap, custom_bindings);
    let mut theme_items: Vec<CommandItem> = themes
        .iter()
        .map(|t| CommandItem {
            label: t.name.clone(),
            hint: None,
            checked: t.id == active_theme,
            action: CommandAction::SetTheme(t.id.clone()),
        })
        .collect();
    if theme_items.is_empty() {
        theme_items.push(CommandItem {
            label: "GitHub Dark".into(),
            hint: None,
            checked: active_theme == "dark",
            action: CommandAction::SetTheme("dark".into()),
        });
    }

    let mut icon_items = vec![
        CommandItem {
            label: "Auto (detect Nerd Font)".into(),
            hint: None,
            checked: active_icon_theme == AUTO_ICONS,
            action: CommandAction::SetIconTheme(AUTO_ICONS.into()),
        },
        CommandItem {
            label: "None".into(),
            hint: None,
            checked: active_icon_theme == NO_ICONS,
            action: CommandAction::SetIconTheme(NO_ICONS.into()),
        },
    ];
    for icon in icon_themes {
        let label = if icon.patched_font {
            format!("{} — needs a patched font", icon.name)
        } else {
            icon.name.clone()
        };
        icon_items.push(CommandItem {
            label,
            hint: None,
            checked: icon.id == active_icon_theme,
            action: CommandAction::SetIconTheme(icon.id.clone()),
        });
    }

    vec![
        leaf("Open file…", Action::Open, Some("Ctrl+P"), &ov),
        leaf("Save file", Action::Save, Some("Ctrl+S"), &ov),
        leaf("Go to line…", Action::Goto, Some("Ctrl+G"), &ov),
        leaf("Undo", Action::Undo, Some("Ctrl+Z"), &ov),
        leaf("Redo", Action::Redo, Some("Ctrl+Y"), &ov),
        group(
            "Find",
            vec![
                leaf("In current file", Action::FindFile, Some("Ctrl+F"), &ov),
                leaf("In project", Action::FindProject, Some("Ctrl+R"), &ov),
                leaf("Replace in current file", Action::FindReplace, Some("Ctrl+F then Tab"), &ov),
                leaf("Replace in project", Action::FindReplaceProject, None, &ov),
            ],
        ),
        group(
            "File",
            vec![
                leaf("Save all", Action::SaveAll, None, &ov),
                leaf("Save without formatting", Action::SaveWithoutFormatting, None, &ov),
                leaf("New file", Action::FileNew, Some("Ctrl+N"), &ov),
                leaf("New folder", Action::FileNewDir, Some("Ctrl+{ALT}+N"), &ov),
                leaf("Rename…", Action::FileRename, Some("r"), &ov),
                leaf("Cut for moving", Action::FileCut, Some("x"), &ov),
                leaf("Copy", Action::FileCopy, Some("c"), &ov),
                leaf("Paste here", Action::FilePaste, Some("p"), &ov),
                leaf("Copy path", Action::FileCopyPath, Some("Ctrl+{ALT}+C"), &ov),
                leaf("Copy relative path", Action::FileCopyRelativePath, None, &ov),
                leaf("Delete…", Action::FileDelete, Some("d"), &ov),
            ],
        ),
        group(
            "Git",
            vec![
                leaf("Diff current file", Action::GitDiffFile, None, &ov),
                leaf("Show all changes", Action::GitDiffAll, Some("a in source control"), &ov),
                leaf(
                    "Toggle diff layout (inline / side-by-side)",
                    Action::GitDiffLayout,
                    Some("S in source control"),
                    &ov,
                ),
                leaf("Stage / unstage selection", Action::GitStage, Some("Space in source control"), &ov),
                leaf("Discard changes", Action::GitDiscard, Some("d in source control"), &ov),
                leaf("Resolve conflict at cursor…", Action::GitConflictResolve, Some("Ctrl+{ALT}+U"), &ov),
                leaf("Accept current change (ours)", Action::GitAcceptOurs, None, &ov),
                leaf("Accept incoming change (theirs)", Action::GitAcceptTheirs, None, &ov),
                leaf("Accept both changes", Action::GitAcceptBoth, None, &ov),
                leaf("Next conflict", Action::GitConflictNext, Some("Ctrl+{ALT}+J"), &ov),
                leaf("Previous conflict", Action::GitConflictPrev, None, &ov),
                leaf("Compare against branch…", Action::GitCompareBranch, None, &ov),
                leaf("Compare against HEAD", Action::GitCompareHead, None, &ov),
                leaf("Show branch diff", Action::GitCompare, Some("B in source control"), &ov),
                leaf("Commit…", Action::GitCommit, None, &ov),
                leaf("Undo last commit", Action::GitUndoCommit, None, &ov),
                leaf("Push", Action::GitPush, None, &ov),
                leaf("Fetch", Action::GitFetch, None, &ov),
                leaf("Pull (fast-forward only)", Action::GitPull, None, &ov),
                leaf("Sync (pull & push)", Action::GitSync, None, &ov),
                leaf("Commit & push…", Action::GitCommitPush, None, &ov),
                leaf("Commit & sync…", Action::GitCommitSync, None, &ov),
                leaf("Commit (amend)…", Action::GitCommitAmend, None, &ov),
                leaf("Commit graph", Action::GitGraph, Some("g in source control"), &ov),
                leaf("Open pull request for this branch", Action::GitPullRequest, Some("P in source control"), &ov),
                leaf("Open pull request on remote", Action::GitOpenPullRequestWeb, Some("o in the pull request"), &ov),
                leaf("Open commit on remote", Action::GitOpenCommitWeb, Some("o in the commit graph"), &ov),
                leaf("Stash changes", Action::GitStash, None, &ov),
                leaf("Stash pop", Action::GitStashPop, None, &ov),
                leaf("Stashes…", Action::GitStashes, None, &ov),
                leaf("File history…", Action::GitFileHistory, None, &ov),
                leaf("Create tag…", Action::GitTagCreate, None, &ov),
                leaf("Delete tag…", Action::GitTagDelete, None, &ov),
                leaf("Add remote…", Action::GitRemoteAdd, None, &ov),
                leaf("Remove remote…", Action::GitRemoteRemove, None, &ov),
                group(
                    "Branch",
                    vec![
                        leaf("Switch branch…", Action::GitBranchSwitch, Some("b in source control"), &ov),
                        leaf("New branch…", Action::GitBranchNew, None, &ov),
                        leaf("New branch from…", Action::GitBranchNewFrom, None, &ov),
                        leaf("Merge branch into current…", Action::GitBranchMerge, None, &ov),
                        leaf("Rename branch…", Action::GitBranchRename, None, &ov),
                        leaf("Delete branch…", Action::GitBranchDelete, None, &ov),
                        leaf("Delete branch (force)…", Action::GitBranchDeleteForce, None, &ov),
                    ],
                ),
            ],
        ),
        group(
            "Review",
            vec![
                leaf("Note this line…", Action::ReviewNote, Some("Ctrl+{ALT}+A"), &ov),
                leaf("Reply to the remark under the cursor…", Action::ReviewReply, None, &ov),
                leaf("Clear review notes", Action::ReviewClear, None, &ov),
            ],
        ),
        group(
            "Problems",
            vec![
                leaf("List problems", Action::ProblemsList, None, &ov),
                leaf("Show problem at cursor", Action::ProblemsDetail, Some("Ctrl+{ALT}+I"), &ov),
                leaf("Next problem", Action::ProblemsNext, Some("F8"), &ov),
                leaf("Previous problem", Action::ProblemsPrev, Some("{ALT}+F8"), &ov),
                leaf("Restart language servers", Action::ProblemsRestart, None, &ov),
                leaf("Language server status", Action::LspStatus, None, &ov),
            ],
        ),
        group(
            "Tabs",
            vec![
                leaf("Switch to…", Action::TabsSwitch, Some("Ctrl+T"), &ov),
                leaf("Close tab", Action::TabsClose, Some("Ctrl+W"), &ov),
                leaf("Reopen closed tab", Action::TabsReopen, Some("Ctrl+{ALT}+T"), &ov),
                leaf("Close other tabs", Action::TabsCloseOthers, None, &ov),
                leaf("Close all tabs", Action::TabsCloseAll, None, &ov),
                leaf("Next tab", Action::TabsNext, Some("Ctrl+{ALT}+→"), &ov),
                leaf("Previous tab", Action::TabsPrev, Some("Ctrl+{ALT}+←"), &ov),
                leaf("Go back", Action::NavBack, Some("Ctrl+{ALT}+Z"), &ov),
                leaf("Go forward", Action::NavForward, Some("Ctrl+{ALT}+Y"), &ov),
            ],
        ),
        group(
            "View",
            vec![
                leaf("Toggle sidebar", Action::ViewSidebar, Some("Ctrl+B"), &ov),
                leaf("Source control (commit / push)", Action::ViewGit, Some("Ctrl+{ALT}+G"), &ov),
                leaf("Collapse folders in sidebar", Action::ViewCollapse, Some("▴ in its header"), &ov),
                leaf("Expand folder and its subfolders", Action::TreeOpenBelow, Some("{ALT}+→ in tree"), &ov),
                leaf("Collapse folder and its subfolders", Action::TreeCloseBelow, Some("{ALT}+← in tree"), &ov),
                leaf("Toggle tree sort (name / size)", Action::TreeToggleSort, Some("S in tree"), &ov),
                leaf("Servers panel", Action::ViewServers, Some("Ctrl+{ALT}+V"), &ov),
                leaf("Preview file (no tab)", Action::ViewPreview, Some("Space in tree"), &ov),
                leaf("Markdown: rendered / source", Action::ViewMarkdown, Some("Ctrl+{ALT}+M"), &ov),
                leaf("Toggle word wrap", Action::ViewWrap, None, &ov),
                leaf("Toggle sidebar position", Action::ViewSidebarPosition, None, &ov),
                leaf("Focus tree / editor", Action::ViewFocus, Some("Tab in · Esc out"), &ov),
            ],
        ),
        group("Themes", theme_items),
        group("File icons", icon_items),
        group(
            "Editor",
            vec![
                leaf("Go to definition", Action::GotoDefinition, Some("F12"), &ov),
                leaf("Find references", Action::GotoReferences, None, &ov),
                leaf("Go to implementation", Action::GotoImplementation, None, &ov),
                leaf("Go to type definition", Action::GotoTypeDefinition, None, &ov),
                leaf("Go to symbol in file", Action::GotoSymbol, None, &ov),
                leaf("Peek calls", Action::GotoCalls, Some("Ctrl+{ALT}+H"), &ov),
                leaf("Show documentation at cursor", Action::GotoHover, Some("Ctrl+{ALT}+K"), &ov),
                leaf("Go to symbol in project", Action::GotoWorkspaceSymbol, None, &ov),
                leaf("Open file under cursor", Action::GotoFile, Some("Ctrl+{ALT}+O"), &ov),
                leaf("Toggle comment", Action::EditorToggleComment, Some("Ctrl+/ · Ctrl+L"), &ov),
                leaf("Move line up", Action::EditorMoveLineUp, Some("{ALT}+↑"), &ov),
                leaf("Move line down", Action::EditorMoveLineDown, Some("{ALT}+↓"), &ov),
                leaf("Duplicate line", Action::EditorDuplicateLine, Some("{ALT}+Shift+↓"), &ov),
                leaf("Go to beginning of line", Action::EditorLineStart, Some("Ctrl+{ALT}+B"), &ov),
                leaf("Delete line", Action::EditorDeleteLine, Some("Ctrl+{ALT}+D"), &ov),
                leaf("Format document", Action::EditorFormat, Some("Ctrl+{ALT}+L"), &ov),
                leaf("Format open files", Action::EditorFormatOpen, None, &ov),
                leaf("Trigger autocomplete", Action::EditorComplete, Some("Ctrl+Space"), &ov),
                leaf("Fold block at cursor", Action::EditorFold, Some("Ctrl+{ALT}+S"), &ov),
                leaf("Unfold block at cursor", Action::EditorUnfold, Some("Ctrl+{ALT}+E"), &ov),
                leaf("Fold everything", Action::EditorFoldAll, None, &ov),
                leaf("Unfold everything", Action::EditorUnfoldAll, None, &ov),
            ],
        ),
        group(
            "Extensions",
            vec![
                leaf("Extensions panel", Action::ViewExtensions, Some("Ctrl+{ALT}+X"), &ov),
                leaf("Check for extension updates", Action::ExtensionsCheck, None, &ov),
                leaf("Update extensions", Action::ExtensionsUpdate, None, &ov),
                leaf("Reload extensions", Action::ExtensionsReload, None, &ov),
            ],
        ),
        group(
            "Workspace",
            vec![
                leaf("Switch workspace…", Action::WorkspaceSwitch, Some("Ctrl+{ALT}+W"), &ov),
                leaf("Switch server…", Action::SwitchServer, None, &ov),
                leaf("Open folder…", Action::WorkspaceOpen, None, &ov),
                leaf("Switch worktree…", Action::WorktreeSwitch, Some("w in source control"), &ov),
                leaf("New worktree…", Action::WorktreeNew, None, &ov),
                leaf("Remove worktree…", Action::WorktreeRemove, None, &ov),
            ],
        ),
        leaf("Settings", Action::Settings, None, &ov),
        leaf("Settings: this project", Action::SettingsProject, None, &ov),
        leaf("Keyboard shortcuts", Action::Help, None, &ov),
        leaf("Quit", Action::Quit, Some("Ctrl+Q"), &ov),
    ]
}

/// Flatten every leaf across all submenu levels: `(trail_prefix, leaf_item)`.
pub fn flatten_leaves(items: &[CommandItem]) -> Vec<(String, CommandItem)> {
    fn walk(items: &[CommandItem], prefix: &str, out: &mut Vec<(String, CommandItem)>) {
        for item in items {
            match &item.action {
                CommandAction::Children(children) => {
                    let next = if prefix.is_empty() {
                        item.label.clone()
                    } else {
                        format!("{prefix} › {}", item.label)
                    };
                    walk(children, &next, out);
                }
                _ => out.push((prefix.to_string(), item.clone())),
            }
        }
    }
    let mut out = Vec::new();
    walk(items, "", &mut out);
    out
}
