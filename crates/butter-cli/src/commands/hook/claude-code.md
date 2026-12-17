# Record Claude Code sessions in butter

Add these hooks to ~/.claude/settings.json, merging them with any hooks you
already have. They run `butter hook claude-code`, which records prompts,
tool calls (not their output), replies, and file edits in the timeline of the
change you're working on. It does nothing outside butter repositories.

{
  "hooks": {
    "UserPromptSubmit": [
      { "hooks": [{ "type": "command", "command": "butter", "args": ["hook", "claude-code"] }] }
    ],
    "PostToolUse": [
      { "hooks": [{ "type": "command", "command": "butter", "args": ["hook", "claude-code"] }] }
    ],
    "PostToolUseFailure": [
      { "hooks": [{ "type": "command", "command": "butter", "args": ["hook", "claude-code"] }] }
    ],
    "Stop": [
      { "hooks": [{ "type": "command", "command": "butter", "args": ["hook", "claude-code"] }] }
    ],
    "SubagentStop": [
      { "hooks": [{ "type": "command", "command": "butter", "args": ["hook", "claude-code"] }] }
    ]
  }
}
