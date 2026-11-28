# VHS Tape: ~11-second wt-radar MCP collision catch demo (real binary, real MCP stdio calls)
# Render from the repository root (after `cargo build --release`):
#   PATH="$PWD/target/release:$PATH" vhs docs/vhs/mcp-collision-demo.tape
# Outputs: docs/assets/demo.gif

Output docs/assets/demo.gif

Require wt-radar
Require jq
Require git

Set Shell "bash"
Set FontFamily "JetBrains Mono"
Set FontSize 14
Set Width 1280
Set Height 500
Set Padding 18
Set Theme "Catppuccin Mocha"
Set TypingSpeed 12ms
Set Framerate 20
Set PlaybackSpeed 1.4

# Seed a disposable repo with 3 linked worktrees (acme-billing, claude, cursor) + parallel agent edits
Hide
Type `export PATH="$PWD/docs/vhs:$PATH" PS1='\[\e[38;5;111m\]acme-billing\[\e[0m\] \[\e[38;5;214m\](cursor)\[\e[0m\] $ '`
Enter
Type `cd "$(docs/vhs/setup-demo-repo.sh)" && clear`
Enter
Sleep 1s
Show

# 1. Two AI coding agents mutate linked worktrees in parallel
Type "# claude & cursor are editing linked worktrees of acme-billing in parallel"
Enter
Type "wt-radar status"
Enter
Sleep 3.2s

Hide
Type "clear"
Enter
Sleep 300ms
Show

# 2. cursor's agent asks the MCP server before editing buildReceipt()
Type "# cursor calls MCP check_collision before editing buildReceipt()"
Enter
Type `mcp-call check_collision '{"file_path":"src/billing.ts","line_start":11}' | jq '{action, guidance}'`
Enter
Sleep 2.4s

# 3. Tier 4 Critical Asset Guard blocks the concurrent migration edit
Type "# ...and before touching the shared DB migration"
Enter
Type `mcp-call check_collision '{"file_path":"db/migrations/001_init.sql"}' | jq '{action, critical_rule_id}'`
Enter
Sleep 3s
