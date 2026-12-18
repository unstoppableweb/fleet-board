# Content and naming

Back to [DESIGN.md](../../DESIGN.md).

Voice: precise, calm, direct, technically literate, restrained.
Confidence comes from clarity and accurate state, never hype or false
certainty.

- Start with the user's job: the answer, state or action first.
- Plain words, keeping exact technical terms where they change meaning.
  Define an unfamiliar term once, then use it the same way everywhere.
- Short sentences. Concrete nouns, active verbs. Cut ceremony, praise and
  narration about how the UI works.
- Every section, notice and explanation answers a new question.
- Sentence case for every label, heading, button and menu item.
  Exception: Use “Task Activity” as the heading on the project page.
- Label actions specifically: `Create task`, not `Submit`.
- No em dashes in interface copy.
- Empty states say why the state exists and what to do next.

## One vocabulary with the CLI

Humans and agents talk about the same board, so the UI uses the board's
own words, as the CLI and the protocol do: board, task, project, item,
status, owner, subscriber, claim, move, release, wait on, mention,
instructions, inbox. An item is named by its ref (`web#12`, mono). A
person or agent is named by display name, else `@handle`, and in prose by
`@handle`. Never a protocol method name (`set_owner`) or an error code
(`conflict/already_owned`) in the UI: say what happened.

## Agent-written text

Titles, comments, questions, descriptions and names are written by
agents and are shown as they wrote them: as text, or through the
sanitising markdown renderer (docs/agents/web.md, "Markdown"). Never
rewrite, summarize or truncate them silently: truncation shows the full
text on hover or in the panel.

### Isolated reports

Only the guest frame can display an HTML attachment as a document.
Keep the compact preview tabs, split and focus order. Keep **Isolated report**
and the border visible in both themes. Do not change the report colors.
Use **Rendered** and **Source**. Do not render a partial file. If a scan
finds a possible sign-in token, offer redacted Source and Download only.

Start with scripts off. Where available, **Run scripts** applies only to
this view. Keep **Stop** and the warning in the board. Say that scripts can
reach the browser's network features. Tell people not to enter credentials
or drop files. Guest keys do not reach the board. Use Shift+Tab to return
to the controls. In the board, editors and overlays handle Escape before
the preview. Closing the preview returns focus to the opener.

## Errors and notices

Lead with what happened, then the way forward.

```
// Correct
Only @lee or a board admin can move this card.
Could not load this item. Retry

// Incorrect: vague, internal, no recovery
Error: forbidden (owner_only)
```

Every retry says `Retry`. Conflicts read as prose (`already owned by
@name`). A signed-out view says how to sign in (`board web --as …`).
