# VHS Tape: wt-radar shell prompt badge + interactive ratatui dashboard (real binary)
# Render from the repository root (after `cargo build --release`):
#   PATH="$PWD/target/release:$PATH" vhs docs/vhs/tui-demo.tape
# Outputs: docs/assets/tui-demo.gif

Output docs/assets/tui-demo.gif

Require wt-radar
Require git

Set Shell "bash"
Set FontFamily "JetBrains Mono"
Set FontSize 14
Set Width 1280
Set Height 600
Set Padding 16
Set Theme "Catppuccin Mocha"
Set TypingSpeed 25ms
Set Framerate 20

# Seed a disposable repo with 3 linked worktrees (acme-billing, claude, cursor) + parallel agent edits
Hide
Type `PS1='\[\e[38;5;111m\]acme-billing\[\e[0m\] \[\e[38;5;214m\](cursor)\[\e[0m\] $ '`
Enter
Type `cd "$(docs/vhs/setup-demo-repo.sh)" && clear`
Enter
Sleep 1s
Show

# Fast shell/tmux/Starship prompt badge
Type "wt-radar prompt"
Enter
Sleep 1.2s

# Launch the interactive ratatui dashboard
Type "wt-radar tui"
Enter
Sleep 2.5s

# Navigate collisions, cycle severity filter, switch panes, refresh, quit
Type "j"
Sleep 700ms
Type "j"
Sleep 700ms
Type "f"
Sleep 1s
Type "f"
Sleep 1s
Tab
Sleep 1s
Type "r"
Sleep 1s
Type "q"
Sleep 500ms
