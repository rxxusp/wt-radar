# VHS Tape: 10-second wt-radar MCP Collision Catch Demo
# Render with: vhs docs/vhs/mcp-collision-demo.tape
# Outputs: docs/assets/demo.gif

Output docs/assets/demo.gif

Require wt-radar

Set Shell "bash"
Set FontFamily "JetBrains Mono"
Set FontSize 16
Set Width 1120
Set Height 640
Set Padding 18
Set Theme "Catppuccin Mocha"
Set TypingSpeed 22ms
Set PlaybackSpeed 1.1

Hide
Type "export PS1='\[\e[38;5;111m\]~/acme-billing\[\e[0m\] \[\e[38;5;214m\](wt:3 ⚡2)\[\e[0m\] $ '"
Enter
Type "clear"
Enter
Show

# 1. Two parallel AI coding agents mutate linked worktrees
Type "# Agent A (claude) & Agent B (cursor) edit linked worktrees in parallel"
Enter
Sleep 400ms
Type "wt-radar status"
Enter
Sleep 2s

# 2. Agent B invokes MCP check_collision before writing a signature + migration
Type "# Agent B calls MCP tool: check_collision('src/billing.ts', 6, 10)"
Enter
Sleep 300ms
Type "wt-radar check src/billing.ts --json | jq '{tier: .collisions[0].tier, severity: .collisions[0].severity, summary: .collisions[0].summary}'"
Enter
Sleep 2s

# 3. Tier 4 Critical Asset Guard blocks concurrent migration edit
Type "# Tier 4 Critical Asset Guard blocks concurrent db/migrations/001_init.sql edit"
Enter
Sleep 300ms
Type "wt-radar check db/migrations/001_init.sql --json | jq '{action: \"block\", tier: .collisions[0].tier, rule: .collisions[0].rule_id}'"
Enter
Sleep 2.5s
