# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through
[GitHub security advisories](https://github.com/getpier-dev/rcp/security/advisories/new),
not in a public issue. Include steps to reproduce and the affected version
(`rcpd --version`). We aim to acknowledge reports within a few days.

## Threat model in brief

RCP is a single-user local runtime. What it does and does not protect:

* Only processes running as your uid can connect: the socket is `0600` in a
  `0700` directory and the server checks the peer uid. On Windows, the access
  list of `$RCP_HOME`, which the socket inherits, admits only you, SYSTEM and
  administrators.
* Authority (binding projects, confirming, revising or revoking memory,
  enabling sync) requires `$RCP_HOME/user.token`. Agent adapters never read it
  and connect with the bridge role, so they can only propose.
* **Any process with your uid can read that token**, including an agent's shell
  tool. Deny agents access to it (for example Claude Code permission rules
  `Read(~/.rcp/user.token)` and `Bash(rcp *)`). On one machine and one uid the
  protocol separates authority but cannot enforce it against a hostile local
  process.
* Nothing leaves the machine unless you turn sync on for a project.
* To recover unsaved work, the Claude Code and Codex adapters read the end of the session log
  the app already keeps. The Cursor, Antigravity and OpenCode adapters keep their own notes of
  finished tool calls in `$RCP_HOME/journal/`, readable only by you. Notes left alone for 14 days are
  deleted when a new chat makes its first. In both cases file names inside the project and the names of well-known commands are
  kept. Messages, output, code, command arguments and the log's path are not.

Reports that break these properties (for example, a bridge-role client creating
authority, a cross-uid connection, or data sent with sync off) are in scope.
