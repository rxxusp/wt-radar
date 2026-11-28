# VHS Tape: wt-radar TUI Dashboard & Shell Prompt Demo
# Render with: vhs docs/vhs/tui-demo.tape
# Outputs: docs/assets/tui-demo.gif

Output docs/assets/tui-demo.gif

Require wt-radar

Set Shell "bash"
Set FontFamily "JetBrains Mono"
Set FontSize 16
Set Width 1120
Set Height 680
Set Padding 16
Set Theme "Catppuccin Mocha"
Set TypingSpeed 28ms

Hide
Type "export PS1='\[\e[38;5;111m\]~/acme-billing\[\e[0m\] $ '"
Enter
Type "clear"
Enter
Show

# Show fast shell/tmux prompt badge
Type "wt-radar prompt --format starship"
Enter
Sleep 1.2s

# Launch interactive ratatui dashboard
Type "wt-radar tui"
Enter
Sleep 2s

# Navigate collisions and cycle severity filter
Type "j"
Sleep 800ms
Type "f"
Sleep 1s
Type "f"
Sleep 1s
Tab
Sleep 1s
Type "r"
Sleep 1.2s
Type "q"
Sleep 800ms
