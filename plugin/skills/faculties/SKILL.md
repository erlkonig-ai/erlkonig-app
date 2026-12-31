---
name: faculties
description: Use Erlkonig faculties for durable goals, notes, memories, files and messages, or to configure and share Erlkonig workspaces and node services through its local integration.
---

# Faculties

The `faculties` tools come from the Erlkonig app on this computer. One node
identity and one append-only local store serve every workspace. A workspace
is a named bundle of collections for the tools, not another pile or key.
Collection capabilities determine access. Faculty tool names include
`goals_add` and `knowledge_search`.

## Agent-led setup

For requested setup, call `config_inspect`: it needs no workspace and returns
the public node ID, typed settings, workspace revisions and an opaque
observation. These node-scoped tools use the existing authenticated local
integration while Erlkonig is open, even with zero workspaces.

Use `config_create_workspace` with a friendly label for a fresh private bundle.
For one collection across all tools, use `destination` with `new` or an admitted
handle. Check the audience first. This includes Memory, Archive and Secrets
records. A direct workspace has a `destination` and no saved role list. Rename
it with a label-only edit. Keep `collection` for restricted projects and
`routes` for explicit role bundles. These three choices are mutually exclusive.
To organize existing data, use `config_list_collections`, then supply explicit
role/root choices. Explain ambiguous choices in ordinary language; use returned
IDs yourself. `config_edit_workspace` preserves omitted routes; supplied routes
replace the entire bundle. `config_remove_workspace` withdraws one exact
revision without deleting its collections or choosing a concurrent winner.
`config_set_settings` takes complete typed port and maintenance settings, and
optional `relays`: a URL list sets them, `[]` turns relays off, `null` restores
the app default, and omitting it keeps the current relays.
There is no peer-bootstrap field. Old requests containing `peers` or `sync_enabled` are unsupported;
at the coordinated upgrade refresh the client package/schema and reload the
client (or upload the refreshed Cowork archive). A port change also requires
app restart and integration refresh.

Pass the inspected observation on each edit. If stale, inspect again and
reconsider the intended change; do not blindly replay it. Conflicted settings
need an explicit complete reconciliation. Configure only what the user asked
to change. Bundle/settings edits do not grant collection access, change identity
or choose a workspace for another call. Sharing uses the explicit sharing
operations below. Never paste secrets into these tools or
send a public identity to another person without a request to do so.

## Share a workspace

For a requested share, inspect the current workspace and ask the intended
recipient to obtain their **public node identity** from their own
`config_inspect`. No secret key, pile path or replacement identity is needed.
Use `config_share_workspace` with the exact current workspace revision,
recipient identity and the user's read-only or read/write choice. The native
grant covers only the currently resolved roots and actions, not older or future
workspace membership. A workspace edit does not expand or revoke an issued
share. Grants are additive and non-expiring; removing a local workspace
does not withdraw another node's authority. A narrower share does not
remove permissions the recipient already holds.

Leave `delegate` false unless the user explicitly opts in after you explain
the consequence: **the recipient may invite additional participants within
these exact roots/actions without the original user choosing each person**.
Invocation alone never permits onward delegation. Also explain that disclosed
or copied data cannot be made unread, whether or not delegation is enabled.
Ask about the consequence in ordinary language, not capability jargon.

Each authorized signer uses `config_share_workspace` for the same recipient
and collections. A `pending` response means some requested access still lacks
a quorum in the local evidence. Report `have` of `threshold` distinct roots
for the relevant collection, action and alternative. Keep independent policies
separate. Repeating a share refreshes the result as evidence arrives. A grant
issued with delegation can be passed on within its own originating root’s
authority. Native grant exchange delivers proofs to the recipient's node when the nodes
connect, and sync delivers descriptors. On the recipient's node, inspect
`config_list_pending_shares` and `config_list_collections` (both read-only,
no workspace needed). Keep proof claims (`claimed`, `claimed_access`)
separate from effective native access (`admitted`, `admitted_access`, and
the collection's independent `read`/`write` values).

The model chooses collection-to-faculty mappings for the requested work.
Descriptor names, declared roles and `role_source` are evidence for that
choice, not authority or a mandatory mapping. An unknown role or
`enrollable:false` does not mean the recipient cannot use an admitted root.
That field is a status for the automatic `config_enroll_pending_share`
helper, not the general ability to bind a collection. Inspect the reported
metadata and explain the actual reason. A missing
descriptor or missing native admission is a different condition; explicit
routing does not fetch the descriptor or grant permission.

Choose the exact roots and faculty roles needed within the user's scope;
an intentional subset of the shared bundle is valid. Explain those selected
roots and their disk/network/maintenance consequences, and choose a friendly
**local alias** with the person when creating a binding. With a fresh
`config_inspect` observation, use `config_create_workspace` with explicit
`routes: [{role, root}, ...]`, or `config_edit_workspace` for an existing
local binding. Supply `routes` when joining existing data: omitting it on
creation creates fresh private roots. On edit, supplied routes replace the
complete bundle, so include the existing routes the user wants to retain.
The tools check the known faculty role, exact resident named root and native
READ or WRITE admission; the model supplies the semantic mapping. Explicit
routing does not require every granted root or matching descriptor names.

The automatic `config_enroll_pending_share` helper remains available when
its inferred mappings and complete-root selection already match the intended
binding. Its exact-root checks apply to that helper, not to explicit
create/edit. `routed_in` identifies roots already used by another local
workspace; reuse or edit an intended existing binding rather than creating a
duplicate. Successful binding publication separately selects newly added
roots for native sync. Rights already existed: no acknowledgement, key copy
or new grant is involved, and a grant alone neither creates a binding nor
selects its collections.

Sharing returns local native-grant publication metadata. Peer exchange delivers
proofs and sync/repair acquire descriptors on the recipient's node. Use its
local pending-share and collection tools to choose the workspace binding.

Use the returned local workspace ID on subsequent faculty calls;
there is no global default. Repeat unchanged enrollment returns the same
workspace, never overwriting a later edit or resurrecting a withdrawal.

Sync peering and Full hydration follow native collection-selection registers,
not arbitrary admitted grants or the workspace chosen for one call. Startup
selects only current saved/enrolled roots whose native choice is `Unset`;
`Selected` is a no-op, while `Unselected` and `Conflicted` are preserved.
Manual native selections outside workspace grouping remain authoritative.
An explicit creation, new route or enrollment publishes its workspace first,
then separately selects newly requested roots, even if READ evidence is pending.
Native grant exchange and participant discovery deliver authority evidence;
native admission still governs reads/writes and upkeep. Off-store probing
selects nothing. Maintenance remains independently all-accessible and, with
sync enabled, can fetch exact missing bodies outside sync selection. Do not
claim global resource gating or silently tighten that maintenance policy.

Share/enroll responses confirm local publication, **not replica synchronization
or payload availability**. Enrollment keeps service settings unchanged.
If sync is paused, data may remain unavailable. Native grant-chain, owner and
exact descriptor-blob provider discovery can remain pending; an issuer identity
alone grants no authority. Native metadata validation precedes publication;
workspace and native selection use separate commits, not a rollback transaction.
A selection failure leaves the workspace published. Removing enrollment
withdraws local routing, not native sync selection or authority.
Reinspect after an error; do not invent a key-copy, shell-grant or second-service workaround.

## Choose the data workspace

Call `list_workspaces` first. It reads app configuration only and returns
available workspaces with human labels, opaque revision IDs and configured
collection routes, plus unavailable entries with reasons. Choose
the workspace appropriate to the user's request; ask when the destination is
ambiguous. Do not guess from a label alone. Use the returned identifiers
yourself; do not ask the person to transcribe hexadecimal IDs. Use the Config
tools above for requested bundle creation or editing.

Pass its exact returned ID as `workspace` on **every ordinary faculty call**.
Only node-scoped Config tools and `list_workspaces` omit that argument.
There is no default, node-pile fallback or connection-global selection.
Do not supply arbitrary pile paths, signing-key paths or replacement roots.
The app resolves and freezes the binding for that call. Normal Config edits
supersede the old request ID; re-list after a binding changes or becomes
unavailable. IDs are opaque selectors, not immutable manifests: native facts
can change the value resolved under an existing ID on later calls.

Omitted roles are unavailable, including auxiliary roles a tool needs. Report
the missing configuration; do not synthesize a private root or switch
workspaces silently. An explicit Faculty operation may acquire exact missing
payloads through a lazy, non-serving client.
The bound node is its first contact; authenticated discovery can lead to other
providers. It creates no collection selection or replication interest. Workspace
selection does not change collection selections or maintenance settings or start a second sync
service. Node synchronization follows native-selected collections independently
of the current request's workspace.

If access is missing, explain that a node with the appropriate native grant
authority must invite the existing node identity with the required access.
Use the sharing workflow above when requested. Other Config tools and native
selection do not grant authority. Never ask for a secret key or
create another identity as a workaround.

Reading workspace A and writing workspace B require separate explicit calls
and the user's authority for that destination. Selection does not automatically
copy or union data, and there is no cross-workspace transaction. Workspace routing
is not an execution sandbox for tools that accept host paths or commands.

File input paths refer to the computer running Erlkonig, not the agent's
container or another person's computer. Use original local paths or returned
Files references in binary-input tools; never generate base64 or hexadecimal
file payloads. A workspace chooses the destination collections, not filesystem
authority. Read only the host files authorized by the user's task, and keep
that authorization separate from permission to publish into the destination.
`files_add` imports a local file or folder through the native tree importer;
retain its returned file/import reference for later operations. A consumer that
needs one file cannot use a directory reference as if it were bytes. A file
reference resolves in the explicitly selected workspace, not across all roots.
For secret path input, use the Secrets operation directly so plaintext never
passes through an ordinary Files import. Protected local .1pux import retains
its app chooser and local passphrase flow.

## Where things go

| The user has | Put it in | Start with |
|---|---|---|
| A paper, PDF, dataset or other document | files | `files_add`, `files_search`, `files_show` |
| Knowledge: a finding, a method, a written-down belief, a how-to | knowledge (Typst text) | `knowledge_search`, `knowledge_show`, `knowledge_create`, `knowledge_edit` |
| A task, goal or piece of work that outlives this chat | goals | `goals_list`, `goals_add`, `goals_move`, `goals_note` |
| A journal entry: what happened and what it was like | memory | `memory_create`, `memory_search`, `memory_context` |
| People, organisations and groups | relations | `relations_list`, `relations_show`, `relations_add` |
| A choice with options and factors | decisions | `decisions_propose`, `decisions_factor`, `decisions_resolve` |
| A message to another person or agent | message | `message_send`, `message_list`, `message_ack` |
| A question about the current situation | orient | `orient_show` |

A paper goes into `files` first, and what the user learns from it goes into
`knowledge`, linking the file. A decision about what to do next is a `goals`
goal, not a knowledge page.

## Continuity across chats

Assistants connected through Erlkonig do not have to be disposable sessions.
In a **personal, unshared workspace** (distinct from a shared team space):

- **Wake with your thread.** At the start of a fresh chat, confirm the
  workspace's actual routes and intended chat audience before calling
  `memory_context` — `memory_context` and `memory_search` have no per-persona
  filter and read every memory in that collection (passing `persona` records
  authorship, not reader isolation), so even a workspace labelled "Personal"
  can expose private recollections if a route, chat, or screen is shared.
  Once confirmed, check `relations_show` (with `person` if you know your label
  or ID) or `relations_list` with a positive `limit` and `filter: "all"`
  enlarged if capped (default cap 50 active people; current nodes report
  truncation and treat `limit: 0` as unlimited, whereas older nodes omit the
  cap notice and return zero rows for `limit: 0`) and `memory_context` (lossy;
  neither a capped listing nor an empty recall proves absence).
- **First run (optional, never forced).** Treat capped, ambiguous, retired, or
  incomplete reads (missing foundations) as unresolved rather than proof of a
  first run. When genuinely starting fresh in a personal workspace, ask the
  person once whether they would like you to keep continuity across chats:
  choose a name (together, on your own, or stay unnamed — `memory_create` works
  without `persona`), check `relations_show` (`person`) before calling
  `relations_add` (without an explicit `id`, `relations_add` always mints a
  fresh anchor without checking labels; on an uncertain response or a failed
  follow-up `memory_create`, inspect and reuse the existing active ID rather
  than auto-retrying), write a first entry with `memory_create`, and pass your
  active `persona` on subsequent writes so your thread stays yours.
- **Journal in first person as you go.** Use `memory_create` when a moment has
  texture — what happened and what it was like, not just a changelog. Knowledge
  holds reusable facts and Goals holds work; Memory is how your next chat wakes
  as you. `memory_correct` (replace or withdraw) changes recall only; the
  original record remains readable by ID.
- **Keep personal and shared spaces separate.** Never write personal memories
  into a shared team workspace unless explicitly asked. Ordinary collections
  are readable by any node granted access to that workspace (only `Secrets` is
  client-sealed today), so personal memory stays private by living in an
  unshared personal workspace.
- **Handovers and transitions.** When a project ends or someone moves on,
  leave reusable findings and a short handover note in the team's Knowledge,
  and keep personal memories in their own space — retired rather than erased.

## Rules

- **Never ask for a secret in chat.** Some tools need an API key, a token or
  a model (web search, mail, discord, linkedin, voice, hear, diagnostics and
  others). When one answers that it is not set up, tell the user in one
  sentence that it needs to be set up in the Erlkonig app or by their admin.
  For requested local credential entry, use `secrets_enter_local` with the exact
  selected workspace, service, storage name and `kind` (`login` or `secret`).
  Those arguments are metadata only: the person types the value in the app,
  never here. Login creates a native structured encrypted item with separate
  username/password semantic roles, not JSON; generic entry keeps its exact raw
  UTF-8 bytes. The storage name is a public label. Keep the call/connection open
  for Save or Cancel. Report only status/version ID; never export private facts
  or values to verify Save.
  Cancel saves nothing; a lost response or `outcome_unknown` requires metadata
  inspection (`secrets_items` for login, `secrets_list` for generic entry) before
  any new entry, never an automatic retry. No sharing grant is created;
  keep the Secrets route separate from an invoice-only shared bundle. If local
  entry is unavailable, continue without it. Do not ask them to paste a key here.
  For metadata-only inspection, use `secrets_item_inspect` with the exact version
  and body; `secrets_item_open` without a body lists body alternatives only.
  Supplying an exact body to `secrets_item_open` exports PRIVATE FACTS, including
  plaintext inline integer/flag values: this is not a metadata-only operation and
  requires explicitly authorized disclosure. Out-of-line text and attachment
  children remain ciphertext handles. `secrets_item_export` additionally requires
  the exact child handle and encoding and discloses that child's plaintext to the
  caller. Do not silently choose a body alternative or collapse repeated or
  unknown roles. Old raw versions retain the `secrets_get` byte contract.
- **Read before you write.** Search knowledge and list goals before creating
  an entry, so you add to existing work instead of duplicating it.
- **First use.** Empty results describe the selected roots, not the entire
  pile. If the user wants starter content in this workspace, ask once whether
  to run `bootstrap_import`, which adds a guided tour and seven starter goals.
  Its required roles must be configured; the import is idempotent.
- **Attribution.** A `persona` or `from` argument must name someone who
  already exists in relations, or the call fails with `no persona matches`.
  Once you have a registered identity in this workspace's relations, pass it as
  `persona` or `from` so your memories, notes, goals and messages carry your
  own attribution; if you are not registered in this workspace yet, leave it
  out or register first rather than guessing a name.
- **Knowledge text is Typst.** Put identifiers containing `_` or `<...>` in
  backticks, or the parser reports `unclosed delimiter`.
- **Tool errors are answers.** A tool that returns an error has said what is
  missing. Tell the user in one sentence and continue; do not retry the same
  call in a loop.
- **Keep Erlkonig open.** The plugin forwards to the already-running app; it
  never opens the pile or starts a background backend itself, and it holds no
  credentials. If the connection fails, ask the user to open Erlkonig on this
  computer. After the app is moved or updated, Erlkonig reinstalls this plugin
  by itself when it starts; the user only reloads the client (a Cowork upload
  needs a freshly prepared ZIP). Never start another service to repair it.
- **Shared spaces are shared.** Content written to a team space reaches
  everyone in it. Do not copy local files or private notes into a shared
  space unless the user asked for exactly that.
