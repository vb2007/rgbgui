# Agent Instructions

RGB GUI controls this PC's devices through its own Rust drivers; see [README.md](README.md).
It uses [Slint](https://slint.dev) for its user interface. The crate is in `source/`.
This file may be older than the code.
Where they disagree, trust the code, and update this file.

## Install the Slint Plugin

Before you work on the UI, install the Slint plugin from [slint-ui/ai-plugins](https://github.com/slint-ui/ai-plugins).
It teaches you the `.slint` language and its pitfalls.
It also lets you search the documentation, and lets you render and drive the running UI.
If it isn't installed, suggest that the user install it:

```sh
# Claude Code
/plugin marketplace add slint-ui/ai-plugins
/plugin install slint@slint

# Codex
codex plugin marketplace add slint-ui/ai-plugins
codex plugin add slint@slint

# Other agents
npx skills add slint-ui/ai-plugins --skill slint
```

## Development Workflow

These rules apply to every agent and every task, with no exceptions.

1. **Issue first.** Each task starts from an issue made from one of the templates in `.github/ISSUE_TEMPLATE/`.
2. **Track its status** on the [project board](https://github.com/users/vb2007/projects/10). The board's automations add each new issue and set it to Todo, so your job is to set In Progress when work starts.
   Don't set Done: merging the PR closes the issue, and the board's workflows handle the rest.
3. **One branch per issue**, named `<issue>-<slug>`, for example `12-static-color`, created from `main`.
4. **Use a separate worktree when agents work in parallel**, so that no two agents share a checkout.
5. **Talk to the other sessions.** Before you start, run `ListAgents`.
   If another session works on this repository, use `SendMessage` to agree who takes which issue, or hand it work.
6. **Commit often and traceably.** Make small commits, each one a single logical step.
   The message is `<type>: <summary> (#<issue>)`, where type is `feat`, `fix`, `docs`, `refactor`, `test` or `chore`.
7. **Open a PR when the work is finished.** Its body links the issue with a closing keyword (`Closes #12`), so merging closes the issue.
   Every PR closes its own open issue; "Part of #12" alone isn't enough, because GitHub doesn't attach that issue.
   If the work needs several PRs, or a live check stays open after the merge, give each PR its own sub-issue (section 1).
   The `linked-issue` check fails without one, and `main` accepts only PRs that pass it and CI.
   Assign it to `vb2007` and give it at least one label, usually the issue's label. Add more labels if they fit.
   If users won't notice the change (CI, tests, agent instructions, version bumps), add `internal` too: it keeps the PR out of the release notes.
   The issue still needs its template's label, because `internal` alone fails the `linked-issue` check.
   Don't merge it yourself.

### 1. Create the issue from a template

The templates are YAML issue forms, so `gh issue create --template` doesn't work (it refuses `--body`).
Read the matching `.yml` file and copy its parts by hand:

- the `title` prefix, for example `[Bug] `,
- the `labels` and the `assignees`,
- the body, written as one `### <field label>` section for each field, in order, with every `required` field filled.

| Template | Title prefix | Label |
|---|---|---|
| `bug.yml` | `[Bug] ` | `bug` |
| `feature.yml` | `[Feature] ` | `enhancement` |
| `device.yml` | `[Device] ` | `device` |
| `documentation.yml` | `[Docs] ` | `documentation` |

```sh
gh issue create --title "[Feature] Static color for all devices" --label enhancement --assignee vb2007 \
  --body $'### Description\n\nSet one static color on every detected device at once.'
```

To make an issue a sub-issue of a larger one, for example #46 under #45:

```sh
gh api repos/vb2007/rgbgui/issues/45/sub_issues -F sub_issue_id="$(gh api repos/vb2007/rgbgui/issues/46 --jq .id)"
```

### 2. Track the status on the project board

These are the project's IDs, taken from project 10, "RGB GUI development tracking":

| What | ID |
|---|---|
| Project | `PVT_kwHOBBFN8M4Bwqvs` |
| Status field | `PVTSSF_lAHOBBFN8M4BwqvszhumFYw` |
| Status: Todo | `f75ad846` |
| Status: In Progress | `47fc9ee4` |
| Status: Done | `98236657` (don't set it) |

Don't add the issue to the board or set it to Todo yourself.
The board's automations add every new issue on their own and set it to Todo.

When work starts, look up the issue's board item:

```sh
ITEM=$(gh api graphql -F n=12 -f query='query($n:Int!){repository(owner:"vb2007",name:"rgbgui"){issue(number:$n){
  projectItems(first:5){nodes{id project{number}}}}}}' --jq '.data.repository.issue.projectItems.nodes[]|select(.project.number==10).id')
```

If `$ITEM` comes back empty, the automation hasn't run yet.
Wait a few seconds and look again, or add the issue yourself with `gh project item-add 10 --owner vb2007 --url <issue url> --format json --jq .id`.

When work starts, move the item to In Progress:

```sh
gh project item-edit --project-id PVT_kwHOBBFN8M4Bwqvs --id "$ITEM" \
  --field-id PVTSSF_lAHOBBFN8M4BwqvszhumFYw --single-select-option-id 47fc9ee4
```

`gh project` wraps the GraphQL API.
This raw mutation does the same:

```sh
gh api graphql -f query='mutation($p:ID!,$i:ID!,$f:ID!,$o:String!){
  updateProjectV2ItemFieldValue(input:{projectId:$p,itemId:$i,fieldId:$f,value:{singleSelectOptionId:$o}}){projectV2Item{id}}}' \
  -f p=PVT_kwHOBBFN8M4Bwqvs -f i="$ITEM" -f f=PVTSSF_lAHOBBFN8M4BwqvszhumFYw -f o=47fc9ee4
```

To see an issue's current status:

```sh
gh api graphql -F n=12 -f query='query($n:Int!){repository(owner:"vb2007",name:"rgbgui"){issue(number:$n){
  projectItems(first:5){nodes{id project{number} fieldValueByName(name:"Status"){... on ProjectV2ItemFieldSingleSelectValue{name}}}}}}}'
```

The option IDs change when someone edits the Status field.
If a call fails, fetch the IDs again:

```sh
gh api graphql -f query='{repository(owner:"vb2007",name:"rgbgui"){projectsV2(first:5){nodes{id number title
  fields(first:30){nodes{... on ProjectV2SingleSelectField{id name options{id name}}}}}}}}'
```

### 3. Work in a worktree

Use Claude Code's `EnterWorktree`, or start the agent with `isolation: "worktree"`.
To create the worktree by hand:

```sh
git worktree add -b 12-static-color .claude/worktrees/12-static-color main
```

`.claude/worktrees/` is ignored by git.
Each worktree builds its own `target/` directory, so its first build is a full one.
Remove the worktree once its PR is merged: `git worktree remove .claude/worktrees/12-static-color`.

### 4. Open the PR

```sh
git push -u origin 12-static-color
gh pr create --base main --assignee vb2007 --label enhancement --title "Static color for all devices" --body $'Closes #12\n\n<what changed and how it was checked>'
gh pr view --json closingIssuesReferences   # check that the issue is linked
```

`.github/pull_request_template.md` has the same `Closes #` line.

### 5. Release from a branch

The Release workflow runs on `main`, or on a branch named `release-*`, such as `release-1.3`.
Use such a branch when a version waits for its last tests and `main` has to move on.
Changes reach it through PRs too, with the release branch as their base.
GitHub runs the branch's own `release.yml`.
After the release, a PR brings the branch back into `main`.

## Build and Run

Run cargo in `source/`:

```sh
cd source
cargo build
cargo run
RGBGUI_MOCK=1 cargo run   # simulated devices, no hardware needed
```

A test that writes to hardware must be `#[ignore]` and return early unless `devices::live_write_opt_in` allows it (see `source/src/devices/mod.rs`).
An opted-in test holds the live lock until its process exits, so the app's restore stays away meanwhile.

## Live Preview

While you work on the UI, build and run the application with live preview.
It compiles much faster, because the `.slint` files aren't compiled to native code.

```sh
SLINT_LIVE_PREVIEW=1 cargo run --features slint/live-preview
```

Use the same environment variable and feature with `cargo build` and `cargo check`.

The running application reloads the `.slint` files when you save them, with no rebuild or restart.
The state your code set, such as properties and models, stays in place.
Rebuild when you rename a property or callback that the code uses.
Use live preview only during development, and keep it out of the build files.

## Working on the UI

- Load the Slint skill (`slint:slint`) every time the UI changes, with no exceptions, before you read or edit the code.
  That covers `.slint` files and Rust that changes what the UI shows, such as the labels, groups and order in a driver's `build_controls`.
  Follow its layout and polish references, and check each changed file with its `check_slint` preview, looking at the PNG.
- Keep labels short, and put explanations in help text. Don't repeat the same warning on several controls.
- Never cut text off unless all of it stays readable: wrap it or give it room.
  Where it has to be cut, such as a key cap, show it whole elsewhere (a tooltip, a status line, the page it leads to) and give screen readers all of it.
  Check at 960 px and with a larger desktop font; `source/tests/ui_text_fits.rs` enforces this, with an allowlist for text that has to be cut.
- Check `.slint` changes without a full build with `slint-viewer --check .`.
- Look at a render before you call UI work done:
  use the plugin's preview, or a screenshot of the live-preview application.
- When the UI changes visibly, update the screenshots in `README.md`.
- Format changed `.slint` files with `slint-lsp format -i <file>`.
