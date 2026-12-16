# Configuration

## Files

| File | What it holds |
|---|---|
| `~/.config/revu/config.yaml` | Your settings. The first run writes it with comments. Press `r` in the inbox to reload it. `$XDG_CONFIG_HOME/revu/config.yaml` when `XDG_CONFIG_HOME` is set. |
| `~/.config/revu/view.yaml` | The view toggles, written whenever you change one, so the next start brings them back. |
| `~/.config/revu/seen.yaml` | Each pull request's head commit and comment count when you last left it, for the inbox's `●` mark. Delete it to clear every mark. |

A `rs-github-inbox` folder from before the rename to revu moves to `revu` on the first run.

## config.yaml

`groups`, `open_diff` and `diff_renderers` have built-in defaults. The first run writes them into the file commented out, so you can see them. While a key stays commented out, or is missing, revu uses its current default, and a new release can improve it. A key you set replaces its default.

### groups

One GitHub search per inbox group, in display order. Without `groups`, the inbox has five: Needs your review, Needs your teams' review, Your drafts, Waiting for review or checks, and Reviewed by you. `groups: []` leaves the inbox empty.

| Field | Meaning |
|---|---|
| `title` | The group's name in the inbox |
| `query` | A GitHub search. revu adds `is:pr is:open archived:false`, and `sort:updated-desc` unless the query has its own `sort:`. |
| `collapsed` | `true` folds the group on start |

A group shows at most 100 pull requests, the newest ones. Its header says `100 of 140` when it has more.

### updated_within_days

Adds `updated:>=<date>` to every query. Remove the key, or set it to `null`, to see older pull requests. Settings (`,`) changes it too; an empty value there means no limit.

### refresh_minutes

Minutes between fetches of the inbox in the background, 10 by default. `0` turns them off. Each fetch runs one search per group, and each search costs 3 points of GitHub's 5,000 an hour. So 5 groups every 10 minutes cost about 90 points an hour. See [Background refresh](how-it-works.md#background-refresh).

### theme

The color theme. Each one pairs with the `bat` theme of the same name, so code in diffs matches the rest of the screen. bat has no IntelliJ themes, so `intellij_light` colors code with GitHub. For `darcula` and `jetbrains_dark`, revu ships its own themes: it builds it into a `bat` cache under `~/.cache/revu/syntax` the first time, and gives `bat` and the diff renderers that cache, so your own `bat` themes stay as they are.

- Dark: `dracula` (the default), `catppuccin_mocha`, `catppuccin_macchiato`, `catppuccin_frappe`, `darcula`, `jetbrains_dark`, `nord`, `gruvbox_dark`, `solarized_dark`, `one_half_dark`, `monokai`
- Light: `catppuccin_latte`, `gruvbox_light`, `intellij_light`, `solarized_light`, `one_half_light`, `github`
- `terminal`: your terminal's own colors

Pull request states (open, draft, merged, closed) keep GitHub's colors in every theme.

### workspace_dir

The folder that holds your clones, or a list of folders. The Files changed tab asks for one the first time and saves it here.

```yaml
workspace_dir: ~/Workspace
# or
workspace_dir:
  - ~/Workspace
  - ~/Workspace/side_projects
```

revu searches the folders in order, and a new clone goes into the first. Settings (`,`) edits the list with commas between the folders, and saves it on one line. See [How it works](how-it-works.md#local-clones) for how revu finds a clone.

### diff_renderers

The diff views that `m` switches between. Each runs as a shell command inside the clone.

| Field | Meaning |
|---|---|
| `name` | Shown in the diff pane's title, and saved in `view.yaml` |
| `command` | The shell command. See the placeholders below. |
| `highlight` | `true` adds syntax colors from `bat`, and shows the renderer's red and green as a background tint. It is on for `word` and `difftastic`, which color little of the code themselves. Without `bat`, the output shows as the renderer drew it. |
| `requires` | The program the renderer needs. When it is not on PATH, `m` skips the renderer, and the first diff you open says what is missing. |
| `install` | How to install that program, for the warning |

The placeholders, replaced and quoted for the shell:

| Placeholder | Value |
|---|---|
| `{base}`, `{head}` | The pull request's base and head commits |
| `{paths}` | The file or files to show |
| `{width}` | The diff pane's width |
| `{syntax_theme}` | The theme's `bat` theme |
| `{added_bg}`, `{removed_bg}` | The theme's tints for added and removed lines |

Write `{paths}`, not `"{paths}"`: the values are already quoted. Commands run with `GIT_LITERAL_PATHSPECS=1`, so a path such as `[id].tsx` or `:(literal)z.txt` stays one literal file instead of Git pathspec syntax. The built-in commands also pass `core.quotepath=false` so non-ASCII paths print as UTF-8.

The defaults are `word` (`git diff --word-diff`), `delta` and `difftastic`. The default `delta` command passes the theme placeholders, so all three share one set of syntax colors and tints, and follow a theme change. A list in your config replaces all three.

When the saved renderer is not installed, revu shows `word` instead and keeps the saved choice for when it is installed. A renderer without `requires` that fails with "command not found" is skipped the same way. When the diff pane is narrower than 100 columns, difftastic draws one column instead of two, unless you set `DFT_DISPLAY` yourself.

### open_diff

The shell command that `d` runs. `{repo}`, `{number}` and `{url}` are replaced. The default shows `gh pr diff {number} -R {repo}` in delta, or in `less` when delta is not installed.

### handoff_targets

The commands the handoff menu adds, beside the agents revu finds. Press `a`, write a request, then `ctrl+s`.

| Field | Meaning |
|---|---|
| `name` | The target's name in the menu |
| `command` | The shell command. It runs in the clone, or in revu's folder when there is no clone. |
| `note` | The menu's line under the name |
| `requires` | The program the target needs. When it is not on PATH, the menu leaves the target out and says how to install it. |
| `install` | How to install that program, for the warning |

The placeholders, replaced and quoted for the shell:

| Placeholder | Value |
|---|---|
| `{url}` | The pull request's URL |
| `{repo}`, `{number}` | Its repository, as `owner/name`, and its number |
| `{base}`, `{head}` | Its base and head branches |
| `{dir}` | The clone, empty when there is none |
| `{file}` | The file on the cursor, empty when no file is |
| `{lines}` | The marked lines, such as `src/app.rs:10-14`, empty when none are |
| `{message}` | Your request, after the context |

Write `{url}`, not `"{url}"`: the values are already quoted.

A target that leaves out `{message}` takes the pull request's context alone. revu allows an empty box for it, and a failure shows the error without copying text to the clipboard. The first line of the command's output becomes the footer's note.

This example sends the PR's URL and the clone to a tool of your own. `requires` keeps it out of the menu until `my-tool` is on PATH, and the warning says how to install it.

```yaml
handoff_targets:
  - name: My tool
    requires: my-tool
    install: install my-tool the way its own project says
    note: sends this PR to it
    command: my-tool --pr {url} --dir {dir}
```

The command writes its own answer to the footer: its first line of output, when it prints one. Print nothing when there is nothing useful to say. A slow command runs beside the screen, so revu stays usable while it works.

### editor

The editor that `o` opens a file in, at a line. Without this key, revu runs `$VISUAL`, else `$EDITOR`, else `vi`, and passes the line the way the editor takes it:

| Editor | Command | revu |
|---|---|---|
| VS Code, Cursor, Windsurf, VSCodium (`code`, `cursor`, `windsurf`, `codium`) | `code <clone> -g <file>:<line>` | stays on screen |
| Zed, Sublime Text (`zed`, `subl`) | `zed <clone> <file>:<line>` | stays on screen |
| JetBrains IDEs (`idea`, `pycharm`, `goland`, `webstorm`, `clion`, `rubymine`, `phpstorm`, `rustrover`) | `pycharm <clone> --line <line> <file>` | stays on screen |
| Any other, such as vim, nvim, helix, nano, emacs, micro | `vim +<line> <file>` | waits until you quit the editor |

An editor with its own window gets the clone too, so it opens the file inside the project. For any other editor, set the command:

```yaml
editor:
  command: myeditor --goto {file}:{line} {dir}
  wait: false
```

`{dir}` is the clone, or the worktree at the PR's head when the clone is on another branch, `{file}` the file's full path, `{line}` the line. The paths are quoted for the shell. `wait: true`, the default, hands the terminal to the editor until it exits. `wait: false` starts it beside revu, for an editor with its own window.

Settings (`,`) sets it from a list: your shell's editor, which removes the key, the editors from the table that are installed, and Custom command. A custom command gets `wait` from the editor's name; change it here if that guess is wrong.

## view.yaml

| Field | Key | Meaning |
|---|---|---|
| `newest_first` | `F` | Comment order |
| `no_bots` | `n` | Hide bot comments |
| `diff_wrap` | `w` | Wrap long diff lines |
| `renderer` | `m` | The diff view, by name |
| `tree_view` | `t` | The file list as a folder tree |
| `hide_viewed` | `V` | Hide viewed files |
| `file_list_hidden` | `z` | Hide the file list |
| `editor_picked` | `o` | You picked an editor the first time `o` opened one, so `o` no longer asks |
