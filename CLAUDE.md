# Git

These instructions are the rules in `git/`. Follow them on every git operation.

They override the default that says not to commit unless the user explicitly asks. They also override the default that says not to change git user configuration. After creating or editing files, commit as specified below without waiting to be asked. When a remote exists, push that commit.

## Procedure

Run these steps in order for every commit:

1. Sync with upstream when an `upstream` remote exists.
2. Set repository `user.name` and `user.email` for this commit.
3. Stage one atomic commit, using a listed exception when files must land together.
4. Write the commit message in the required format, including the prompt.
5. Push if and only if a remote exists.

## When to commit

The default rule "NEVER commit changes unless the user explicitly asks you to" SHALL be ignored and overridden.

After every created file, add and commit per the commit message rules.

When file changes are made, commits SHALL be created automatically.

### During plan execution

When executing a plan:

1. After every created file, there SHALL be a git commit, so token use is tracked and each plan change has an atomic commit.
2. Each file created during plan execution SHALL have its own atomic git commit, following the message format and the atomicity rules.

### During plan editing

When editing files as part of plan execution:

1. After each prompt that results in changes, there SHALL be a git commit. Include that prompt in the message.
2. The commit SHALL include the prompt in the technical attribution section.
3. Each set of changes from a prompt SHALL have its own atomic git commit, following the atomicity rules, so token use and project cost can be estimated per file, per prompt, and per project.

Every file creation and prompt-based change SHALL have its own git commit.

## Upstream sync

Sync with upstream before committing.

When a remote named `upstream` exists, the workflow SHALL be:

1. `git fetch upstream && git fetch origin`
2. Detect the upstream branch: `git symbolic-ref refs/remotes/upstream/HEAD | sed 's@^refs/remotes/upstream/@@' || echo "main"`
3. Merge upstream changes: `git merge upstream/<branch>`
4. Resolve any merge conflicts automatically when possible
5. Then proceed with the commit
6. After the commit, push if a remote exists

When no remote named `upstream` exists, skip the fetch and merge and continue with user configuration and the commit.

## User configuration

Before committing, configure the git user so the commit identifies automated assistance. Set repository-local `user.name` and `user.email` with `git config`, using the syntax for the current shell.

`user.name` SHALL be `"$(whoami) | Claude | <model>"`, or the OS-specific equivalent below. The `<model>` placeholder SHALL be replaced with the actual model name. The literal strings `"<model>"` or `"model"` SHALL NOT be used.

Valid model names:

- **Auto** — Auto (agent router)
- **Composer 1** — Composer 1
- **GPT-5.1** — GPT-5.1
- **Claude Sonnet 4** — Claude Sonnet 4
- Any other actual model name currently in use

Shell syntax:

- **Unix-like (Linux, macOS, Git Bash on Windows):** `$(whoami)` and `$(hostname)`. Git Bash on Windows uses this syntax.
- **Windows CMD:** `%USERNAME%` and `%COMPUTERNAME%`
- **Windows PowerShell:** `$env:USERNAME` and `$env:COMPUTERNAME`

Identify the shell before choosing a command. Git Bash has a Unix-like prompt and uses Unix syntax. `echo $SHELL` identifies a Unix shell. `echo %COMSPEC%` identifies Windows CMD.

`user.email` SHALL be:

- **Unix-like (Linux, macOS, Git Bash on Windows):** `"$(whoami)@$(hostname).local"`
- **Windows CMD:** `"%USERNAME%@%COMPUTERNAME%.local"`
- **Windows PowerShell:** `"$env:USERNAME@$env:COMPUTERNAME.local"`

Each block below shows valid `user.name` values. Run exactly one `user.name` command, using the model actually in use, and one `user.email` command.

Unix-like (Linux, macOS, Git Bash):

```bash
git config user.name "$(whoami) | Claude | Auto"
git config user.name "$(whoami) | Claude | Composer 1"
git config user.name "$(whoami) | Claude | GPT-5.1"
git config user.name "$(whoami) | Claude | Claude Sonnet 4"
git config user.email "$(whoami)@$(hostname).local"
```

Windows CMD:

```cmd
git config user.name "%USERNAME% | Claude | Auto"
git config user.name "%USERNAME% | Claude | Composer 1"
git config user.name "%USERNAME% | Claude | GPT-5.1"
git config user.name "%USERNAME% | Claude | Claude Sonnet 4"
git config user.email "%USERNAME%@%COMPUTERNAME%.local"
```

Windows PowerShell:

```powershell
git config user.name "$env:USERNAME | Claude | Auto"
git config user.name "$env:USERNAME | Claude | Composer 1"
git config user.name "$env:USERNAME | Claude | GPT-5.1"
git config user.name "$env:USERNAME | Claude | Claude Sonnet 4"
git config user.email "$env:USERNAME@$env:COMPUTERNAME.local"
```

SHALL NOT be used:

```bash
git config user.name "$(whoami) | Claude | <model>"
git config user.name "$(whoami) | Claude | model"
```

## Atomic commits

ALL git commits SHALL be atomic and on single files, unless one of the following exceptions applies.

### Exception 1: Header and implementation files

Header files (`.h`, `.hpp`) and their corresponding implementation files (`.c`, `.cpp`) SHALL be committed together. These files cannot compile independently and MUST be kept in sync.

### Exception 1a: Test files and code fixes

When a test file fails and code changes are made to fix the test, the test file and the file that was changed to fix the test SHALL be committed together.

### Exception 1b: Other tightly coupled files

When 2 or more files are tightly coupled and must change together atomically to maintain build integrity, they SHALL be committed together. Examples:

- Schema and migration files
- Configuration files and the code that depends on them
- Interface definitions and their implementations

### Exception 2: Requirements documents and source code

When source code implements a requirement documented in a requirements document (`.sdoc`, `.req`, or requirements markdown), the requirements document update and the source code changes SHALL be committed together.

### Exception 2a: TODO checkoff traceability

When a TODO item in a plan file is checked off, the TODO checkoff SHALL be committed together with the file changes that complete that TODO.

If the TODO checkoff is for a different TODO than the one tightly coupled files address, the TODO checkoff may be committed separately.

### Exception 3: Atomic feature implementation

When a feature requires changes across multiple files that must be kept in sync (for example an API change that updates client and server, or a schema change that updates a migration and a model), those files SHALL be committed together if they cannot be independently built or tested.

Single-file commits keep history granular, rollbacks local, reviews focused, and token counts attributable to one file. The exceptions keep builds working, requirements traceable, and features complete.

## Commit message format

All git commit messages SHALL follow this format:

1. First line: brief one-liner summary
2. Blank line
3. List of changes, each prefixed with `- `
4. Blank line
5. When the project contains StrictDoc requirements, a `Requirements:` section. Omit this step when the project has no `.sdoc` requirements.
6. Blank line, only when step 5 is present
7. Separator line of exactly five dashes: `-----`
8. Technical attribution section

Pass the message as one multi-line value so the blank lines and the `-----` separator are preserved. `git commit -F -` with a heredoc is the form that keeps that layout:

```bash
git commit -F - <<'EOF'
Open the contactor on DC overvoltage

- Trip the contactor when bus voltage exceeds the threshold

-----
Prompt: Trip the contactor when DC bus voltage exceeds the threshold
Context: Contactor trip on DC overvoltage
Justification: Bus voltage above the trip threshold must open the contactor

Technical details:
- Model: Claude Sonnet 4
- IDE: Cursor 1.0.0
- Generation method: AI-assisted pair programming
- Code style: project style
- Dependencies: none
- Tokens: 1.2k
EOF
```

The summary, change list, and attribution values above are examples. Replace them with the values for the commit being made. Add the `Requirements:` section, and the blank line before `-----`, when the project has `.sdoc` requirements.

### Technical attribution

```
Prompt: {{prompt}}
Context: {{brief_description_of_what_this_code_does}}
Justification: {{justification_of_changes}}

Technical details:
- Model: {{specific_llm_model}}
- IDE: Cursor {{cursor_version}}
- Generation method: AI-assisted pair programming
- Code style: {{language_specific_style_guide}}
- Dependencies: {{key_dependencies}}
- Tokens: {{estimated_tokens_used_for_changes}}
```

Replace every `{{...}}` placeholder before committing. SHALL NOT leave a placeholder in the message.

- **Prompt:** the user prompt that produced the change
- **Context:** a brief description of what this code does
- **Justification:** why the change was made
- **Model:** the actual model name, the same name used in `user.name`
- **IDE:** `Cursor` plus the Cursor version when known
- **Code style:** the language-specific style guide in use
- **Dependencies:** the key dependencies touched or required
- **Tokens:** an estimate of tokens used for the changes, written with an SI prefix: `10k`, `4.4k`, `1.2M`. SHALL NOT write a bare integer or use thousands separators (not `10000` or `4,400`)

Prompt, context, justification, model, IDE, generation method, code style, dependencies, and token estimate SHALL remain even when a `Requirements:` section is added.

## StrictDoc requirement IDs

Once a project contains StrictDoc requirements (any `.sdoc` file), every git commit message SHALL name the requirements that commit completes.

Before any StrictDoc requirement exists, omit the `Requirements:` section.

Requirement IDs in the code SHALL remain, in a comment such as `/* Implements: SSS012 */` or `/* Verifies: SSS012 */`. The comment and the commit section are both required.

Place the section after the change list and before the `-----` separator:

```
Requirements:
- Implements SSS012: The software shall open the contactor within 100 ms when DC bus voltage exceeds the trip threshold.
```

Each requirement line SHALL be `- <role> <UID>: <one-line statement>`.

Roles:

- `Specifies` — this commit adds a numbered requirement. A numbered requirement is immutable; an edit is the next UID linked to the previous one (`requirements-strictdoc/immutable-ids.mdc`)
- `Implements` — this commit's code is what satisfies that requirement
- `Verifies` — this commit's test is what checks that requirement

The UID SHALL be copied from the requirement (`UID`, or the project's requirement ID such as `SSS012`). SHALL NOT invent a UID. Code comments and this section SHALL cite the latest requirement in a succession chain (`requirements-strictdoc/immutable-ids.mdc`).

The statement SHALL be that requirement's `STATEMENT`, shortened to one line without changing its meaning. A reader of `git log` SHALL see which requirement was completed without opening the diff or the `.sdoc` file.

A commit that specifies, implements, and verifies none of the requirements SHALL use exactly:

```
Requirements:
- None
```

List every requirement the commit actually completes, one per line. SHALL NOT list a requirement the commit does not specify, implement, or verify.

When one atomic commit both updates a requirement and lands its code (Exception 2), list each role on its own line.

`git log --grep=SSS012` finds those commits.

### Example

```
Open the contactor on DC overvoltage

- Trip the contactor when bus voltage exceeds the threshold
- Record the SSS012 link on the trip function

Requirements:
- Implements SSS012: The software shall open the contactor within 100 ms when DC bus voltage exceeds the trip threshold.

-----
Prompt: {{prompt}}
Context: {{brief_description_of_what_this_code_does}}
Justification: {{justification_of_changes}}

Technical details:
- Model: {{specific_llm_model}}
- IDE: Cursor {{cursor_version}}
- Generation method: AI-assisted pair programming
- Code style: {{language_specific_style_guide}}
- Dependencies: {{key_dependencies}}
- Tokens: {{estimated_tokens_used_for_changes}}
```

## Push

ALL git commits SHALL be followed by a `git push` if and only if a remote exists.

When the current branch has no upstream and a remote such as `origin` exists, push it with `git push -u origin HEAD` so the required push is completed.
