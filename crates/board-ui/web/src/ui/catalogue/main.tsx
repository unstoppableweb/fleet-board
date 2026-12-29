// The primitives' catalogue: every primitive in its variants and states, for
// headless screenshots (scripts/ui-screenshots.sh) in place of Storybook.
// Built on its own (vite.catalogue.config.ts); it never ships in `dist/`.
import { createSignal, For, type JSX } from "solid-js";
import { render } from "solid-js/web";
import "../../styles/tokens.css";
import "../../styles/catalogue-tokens.css";
import { Button, IconButton } from "../Button";
import { Chip, SegmentedChip } from "../Chip";
import { Combobox } from "../Combobox";
import { ConfirmDialog } from "../ConfirmDialog";
import { TextArea, TextField } from "../Field";
import { SearchField } from "../SearchField";
import { PriorityIcon } from "../Glyph";
import { StatusGlyph } from "../StatusGlyph";
import { CloseIcon } from "../icons";
import { PlusIcon } from "../panelIcons";
import { Badge, Count, Dot } from "../Marker";
import { MenuButton, MenuList, type MenuItem } from "../Menu";
import { Notice } from "../Notice";
import { Popover } from "../Popover";
import { Select, SelectMany } from "../Select";
import { registerShortcut } from "../shortcuts";
import { tabIds, Tabs } from "../Tabs";
import { Tooltip } from "../Tooltip";
import "./catalogue.css";

// Shortcuts shown by the examples ("menus teach shortcuts"). `c` counts its presses, so the
// guard (never while typing, in a dialog or in a menu) can be seen.
const [presses, setPresses] = createSignal(0);
registerShortcut({ id: "item.create", key: "c", scope: "board", label: "New task", run: () => setPresses((n) => n + 1) });
registerShortcut({ id: "item.assign", key: "a", scope: "card", label: "Assign", run: () => undefined });
registerShortcut({ id: "palette.open", key: "Mod+k", scope: "global", label: "Command palette", run: () => undefined, whileTyping: true });

const statuses = ["backlog", "queued", "active", "review", "blocked", "done", "duplicate", "unknown"] as const;
const priorities = ["urgent", "high", "medium", "low", "none"] as const;

function Section(props: { title: string; testid: string; children: JSX.Element }): JSX.Element {
  return (
    <section class="cat-section" data-testid={props.testid}>
      <h2>{props.title}</h2>
      {props.children}
    </section>
  );
}

const statusItems: MenuItem[] = [
  { id: "backlog", label: "Backlog", icon: () => <StatusGlyph category="backlog" />, count: 49, kind: "radio" },
  { id: "todo", label: "Todo", icon: () => <StatusGlyph category="queued" />, count: 12, kind: "radio", checked: true },
  { id: "doing", label: "In Progress", icon: () => <StatusGlyph category="active" />, count: 4, kind: "radio" },
  { id: "review", label: "In Review", icon: () => <StatusGlyph category="review" />, count: 2, kind: "radio" },
  { id: "blocked", label: "Blocked", icon: () => <StatusGlyph category="blocked" />, count: 1, kind: "radio" },
  { id: "done", label: "Done", icon: () => <StatusGlyph category="done" />, count: 210, kind: "radio" },
  { id: "duplicate", label: "Duplicate (not yet)", icon: () => <StatusGlyph category="duplicate" />, kind: "radio", disabled: true },
];

const actionItems: MenuItem[] = [
  { id: "assign", label: "Assign to…", shortcut: "item.assign", group: "edit" },
  { id: "status", label: "Status", submenu: statusItems, group: "edit" },
  { id: "priority", label: "Priority", group: "edit", submenu: priorities.map((p) => ({ id: p, label: p === "none" ? "No priority" : p[0]?.toUpperCase() + p.slice(1), icon: () => <PriorityIcon priority={p} />, kind: "radio", checked: p === "high" })) },
  { id: "labels", label: "Labels", group: "edit", submenu: (query) => asyncLabels(false)(query) },
  { id: "copy", label: "Copy link", shortcut: "Mod+k", group: "edit" },
  { id: "details", label: "Edit details…", group: "edit", testid: "cat-actions-details" },
  { id: "archive", label: "Archive (not yet)", disabled: true, group: "edit" },
  { id: "delete", label: "Delete…", destructive: true, group: "danger", testid: "cat-actions-delete" },
];

const boards: MenuItem[] = ["design", "docs", "fleet-board", "fleet-rs", "intake", "a-very-long-board-slug-for-truncation"].map((slug, i) => ({
  id: slug,
  label: slug,
  kind: "checkbox",
  checked: i === 2 || i === 3,
  title: slug,
}));

const people = Array.from({ length: 240 }, (_, i): MenuItem => ({ id: `agent-${i}`, label: `agent-${String(i).padStart(3, "0")}`, keywords: `Agent ${i}` }));

/** An async source: answers after a pause; `fail` makes it fail, for the error state. */
const asyncLabels = (fail: boolean) => (query: string): Promise<readonly MenuItem[]> =>
  new Promise((resolve, reject) =>
    setTimeout(() => (fail ? reject(new Error("offline")) : resolve(["bug", "ui", "perf", "docs", "infra"].filter((l) => l.includes(query.toLowerCase())).map((l) => ({ id: l, label: l, kind: "checkbox" as const })))), 300),
  );

/** The async labels as plain rows: a pick closes the list. */
const oneLabel = (query: string): Promise<readonly MenuItem[]> => asyncLabels(false)(query).then((items) => items.map(({ id, label }) => ({ id, label })));

/** Fails its second ask only, then answers again (after Retry): plain rows. */
const failsOnce = (): ((query: string) => Promise<readonly MenuItem[]>) => {
  let asks = 0;
  return (query) => {
    asks += 1;
    return asks === 2 ? new Promise((_, reject) => setTimeout(() => reject(new Error("offline")), 300)) : oneLabel(query);
  };
};
const onceFailing = failsOnce();

/** Answers the first ask, then fails: the error state over rows kept from before. */
const flakyLabels = (): ((query: string) => Promise<readonly MenuItem[]>) => {
  let asks = 0;
  const ok = asyncLabels(false);
  return (query) => {
    asks += 1;
    return asks === 1 ? ok(query) : new Promise((_, reject) => setTimeout(() => reject(new Error("offline")), 300));
  };
};

// Made once: a JSX prop is read through a getter, so a call there would make a new source per read.
const flaky = flakyLabels();

function Catalogue(): JSX.Element {
  const [tab, setTab] = createSignal("tasks");
  const [select, setSelect] = createSignal("high");
  const [many, setMany] = createSignal<string[]>([]);
  const [search, setSearch] = createSignal("");
  const [title, setTitle] = createSignal("Ship the release");
  const [body, setBody] = createSignal("");
  const [confirm, setConfirm] = createSignal(false);
  const [details, setDetails] = createSignal(false);
  const [detailsPriority, setDetailsPriority] = createSignal("medium");
  // What the async pickers picked, and the popover's confirmed removals: the kit spec reads them.
  const [picked, setPicked] = createSignal("");
  const [removeAsk, setRemoveAsk] = createSignal(false);
  const [removed, setRemoved] = createSignal(0);
  let detailsTrigger: HTMLButtonElement | undefined;
  const [chosen, setChosen] = createSignal<string[]>(["fleet-board"]);
  const boardItems = (): MenuItem[] => boards.map((b) => ({ ...b, checked: chosen().includes(b.id) }));
  // The Board filter's shape: a reset row while some are chosen (it leaves once picked).
  const filterItems = (): MenuItem[] => (chosen().length === 0 ? boardItems() : [...boardItems(), { id: "all", label: "All boards", group: "reset", testid: "cat-menu-all" }]);
  return (
    <main class="cat-page" data-testid="catalogue">
      <h1>fleet-board primitives</h1>

      <Section title="Button" testid="cat-buttons">
        <For each={["md", "sm"] as const}>
          {(size) => (
            <div class="cat-row">
              <Button size={size} variant="primary" shortcut="item.create">
                New task
              </Button>
              <Button size={size}>Secondary</Button>
              <Button size={size} variant="ghost">
                Ghost
              </Button>
              <Button size={size} variant="ghost-destructive">
                Remove
              </Button>
              <Button size={size} variant="destructive">
                Delete
              </Button>
              <Button size={size} disabled>
                Disabled
              </Button>
              <Button size={size} variant="primary" busy>
                Saving…
              </Button>
              <span>
                Inline <Button variant="link">Retry</Button> action
              </span>
              <IconButton size={size} label="Add" icon={() => <PlusIcon />} shortcut="item.create" testid={size === "md" ? "cat-icon-button" : undefined} />
              <IconButton size={size} label="Close" icon={() => <CloseIcon />} />
            </div>
          )}
        </For>
      </Section>

      <Section title="Markers" testid="cat-markers">
        <div class="cat-row">
          <For each={["neutral", "info", "success", "warning", "danger", "special"] as const}>{(tone) => <Badge tone={tone}>{tone}</Badge>}</For>
        </div>
        <div class="cat-row">
          <span>
            Backlog <Count value={49} />
          </span>
          <Count value={3} variant="capsule" />
          <Count value={128} variant="capsule" tone="info" label="128 unread" testid="cat-count-label" />
          <Count value={50} partial />
          <Dot tone="info" label="Unread" />
          <Dot label="Filter on" />
          <Dot tone="danger" label="Connection lost" />
        </div>
      </Section>

      <Section title="StatusGlyph and PriorityIcon" testid="cat-glyphs">
        <div class="cat-row">
          <For each={statuses}>
            {(c) => (
              <span>
                <StatusGlyph category={c} label={c} /> <span class="cat-label">{c}</span>
              </span>
            )}
          </For>
        </div>
        <div class="cat-row">
          <For each={statuses}>{(c) => <StatusGlyph category={c} size="md" label={c} />}</For>
          <span>
            <StatusGlyph category="active" color="#2664FF" label="active, own color" /> <span class="cat-label">a status's own color</span>
          </span>
        </div>
        <div class="cat-row">
          <For each={priorities}>
            {(p) => (
              <span>
                <PriorityIcon priority={p} /> <span class="cat-label">{p}</span>
              </span>
            )}
          </For>
        </div>
      </Section>

      <Section title="Chip" testid="cat-chips">
        <div class="cat-row">
          <Chip label="bug">bug</Chip>
          <Chip label="In Progress" icon={() => <StatusGlyph category="active" />} onClick={() => undefined}>
            In Progress
          </Chip>
          <Chip label="ui" onRemove={() => undefined}>
            ui
          </Chip>
          <Chip label="a very long label value that truncates in its chip" onRemove={() => undefined}>
            a very long label value that truncates in its chip
          </Chip>
          <SegmentedChip
            label="Status is In Progress"
            segments={[
              { kind: "property", text: "Status", onClick: () => undefined },
              { kind: "operator", text: "is", onClick: () => undefined },
              { kind: "value", text: "In Progress", icon: () => <StatusGlyph category="active" />, onClick: () => undefined },
            ]}
            onRemove={() => undefined}
            testid="cat-segmented"
          />
          <SegmentedChip
            label="Priority is High"
            segments={[
              { kind: "property", text: "Priority", onClick: () => undefined },
              { kind: "operator", text: "is" },
              { kind: "value", text: "High", icon: () => <PriorityIcon priority="high" />, onClick: () => undefined },
            ]}
            testid="cat-segmented-static"
          />
        </div>
      </Section>

      <Section title="Fields, Select, Combobox, Tabs" testid="cat-fields">
        <div class="cat-grid">
          <TextField label="Title" value={title()} onInput={setTitle} help="Shown on the card." />
          <TextField label="Slug" value="Web UI" onInput={() => undefined} error="Lowercase letters, digits and dashes only." />
          <TextField label="Board (disabled)" value="fleet-board" onInput={() => undefined} disabled />
          <TextField label="Title (dialog size)" size="md" value={title()} onInput={setTitle} />
          <TextArea label="Description (optional)" value={body()} onInput={setBody} placeholder="Markdown…" onSubmit={() => undefined} />
          <SearchField label="Search tasks" placeholder="Search tasks" shortcut="/" value={search()} onInput={setSearch} testid="cat-search" />
          <SearchField label="Search tasks (with a query)" placeholder="Search tasks" shortcut="/" value="login" onInput={() => undefined} />
          <Select
            label="Priority"
            value={select()}
            onChange={setSelect}
            testid="cat-select"
            options={priorities.map((p) => ({ value: p, label: p === "none" ? "No priority" : (p[0]?.toUpperCase() ?? "") + p.slice(1), icon: () => <PriorityIcon priority={p} /> }))}
          />
          <Select label="Board (placeholder)" placeholder="Choose a board" value="" onChange={() => undefined} testid="cat-select-empty" options={[{ value: "web", label: "web" }, { value: "ops", label: "ops" }]} />
          <SelectMany
            label="Subscribers (optional)"
            placeholder="No subscribers"
            values={many()}
            onToggle={(id) => setMany(many().includes(id) ? many().filter((other) => other !== id) : [...many(), id])}
            testid="cat-select-many"
            options={["agent-001", "agent-002", "agent-003"].map((id) => ({ value: id, label: `@${id}` }))}
          />
          <Combobox label="Assign to" items={people} onSelect={() => undefined} placeholder="Search agents…" testid="cat-combobox" create={{ run: () => undefined }} maxItems={50} />
          <Combobox label="Labels (async)" items={asyncLabels(false)} onSelect={() => "keep"} multiple placeholder="Search labels…" testid="cat-combobox-async" />
          <Combobox label="Labels (fails after its first answer)" items={flaky} onSelect={() => "keep"} multiple placeholder="Type to fail…" testid="cat-combobox-flaky" />
          <Combobox label="Label (async, picks one)" items={oneLabel} onSelect={(item) => void setPicked(item.id)} create={{ run: (q) => setPicked(`create:${q}`) }} placeholder="Search labels…" testid="cat-combobox-pick" />
          <Combobox label="Label (fails once, then Retry)" items={onceFailing} onSelect={(item) => void setPicked(`retry:${item.id}`)} placeholder="Search labels…" testid="cat-combobox-retry" />
          <Combobox label="Search agents (hidden label)" hideLabel items={people} onSelect={() => undefined} placeholder="Search agents…" testid="cat-combobox-hidden" />
          <div>
            <Tabs
              label="View"
              value={tab()}
              onChange={setTab}
              id="cat-view"
              testid="cat-tabs"
              tabs={[
                { id: "tasks", label: "Tasks", count: 128 },
                { id: "projects", label: "Projects", count: 6 },
              ]}
            />
            {/* Its panel, wired by the ids Tabs exposes. */}
            <div class="cat-label" role="tabpanel" id={tabIds("cat-view", tab()).panel} aria-labelledby={tabIds("cat-view", tab()).tab} data-testid="cat-tabpanel">
              {tab() === "tasks" ? "128 tasks" : "6 projects"}
            </div>
            <output class="cat-label" data-testid="cat-shortcut-presses">
              C pressed {presses()} times
            </output>
          </div>
        </div>
      </Section>

      <Section title="Menu" testid="cat-menus">
        <div class="cat-row">
          <MenuButton label="Boards to show" items={filterItems()} triggerTestid="cat-menu-trigger" layerTestid="cat-menu-layer" onSelect={(item) => {
            if (item.id === "all") setChosen([]);
            else setChosen((now) => (now.includes(item.id) ? now.filter((id) => id !== item.id) : [...now, item.id]));
            return "keep";
          }}>
            <span>Boards</span> <strong>{chosen().length === 0 ? "All" : `${chosen().length} of ${boards.length}`}</strong>
          </MenuButton>
          <MenuButton
            label="Item actions"
            items={actionItems}
            variant="secondary"
            triggerTestid="cat-actions-trigger"
            layerTestid="cat-actions-menu"
            onSelect={(item) => {
              // Rows that open a dialog: focus comes back to this trigger when it closes.
              if (item.id === "delete") setConfirm(true);
              else if (item.id === "details") setDetails(true);
            }}
          >
            Actions
          </MenuButton>
          <MenuButton label="Labels (async)" items={asyncLabels(false)} triggerTestid="cat-async-menu-trigger" layerTestid="cat-async-menu" onSelect={(item) => void setPicked(`menu:${item.id}`)}>
            Labels
          </MenuButton>
          <output class="cat-label" data-testid="cat-picked">
            {picked()}
          </output>
        </div>
        <div class="cat-grid">
          <div class="cat-surface" data-testid="cat-menu-actions">
            <MenuList label="Item actions" items={actionItems} autoFocus="list" onSelect={() => undefined} onClose={() => undefined} />
          </div>
          <div class="cat-surface" data-testid="cat-menu-destructive">
            {/* A destructive row listed mid-way: the menu moves it to its own last group. */}
            <MenuList
              label="Board actions"
              items={[
                { id: "rename", label: "Rename…" },
                { id: "delete", label: "Delete board…", destructive: true },
                { id: "duplicate", label: "Duplicate" },
              ]}
              autoFocus="list"
              onSelect={() => undefined}
              onClose={() => undefined}
            />
          </div>
          <div class="cat-surface" data-testid="cat-menu-status">
            <MenuList label="Status" items={statusItems} filter="none" autoFocus="list" onSelect={() => undefined} onClose={() => undefined} />
          </div>
          <div class="cat-surface" data-testid="cat-menu-boards">
            <MenuList label="Boards" items={boardItems()} autoFocus="list" onSelect={() => "keep"} onClose={() => undefined} />
          </div>
          <div class="cat-surface" data-testid="cat-menu-capped">
            <MenuList label="Members" items={people} maxItems={6} autoFocus="list" onSelect={() => undefined} onClose={() => undefined} />
          </div>
          <div class="cat-surface" data-testid="cat-menu-create">
            <MenuList label="Labels" mode="listbox" query={() => "regression"} items={[{ id: "bug", label: "bug" }]} create={{ run: () => undefined }} onSelect={() => undefined} onClose={() => undefined} />
          </div>
          <div class="cat-surface" data-testid="cat-menu-error">
            <MenuList label="Labels" items={asyncLabels(true)} onSelect={() => undefined} onClose={() => undefined} autoFocus="list" />
          </div>
          <div class="cat-surface" data-testid="cat-menu-empty">
            <MenuList label="Labels" mode="listbox" query={() => "zzz"} items={[{ id: "bug", label: "bug" }]} onSelect={() => undefined} onClose={() => undefined} />
          </div>
          <div class="cat-surface" data-testid="cat-menu-footer">
            <MenuList
              label="Status"
              items={statusItems.slice(0, 3)}
              autoFocus="list"
              onSelect={() => undefined}
              onClose={() => undefined}
              footer={(info) => <span>Show {6 - info.shown} options with no matches</span>}
            />
          </div>
        </div>
      </Section>

      <Section title="Notice" testid="cat-notices">
        <div class="cat-grid">
          <Notice intent="info">The daemon does not support relations yet. Upgrade it to link tasks.</Notice>
          <Notice intent="success">Saved. The board's instructions are at version 4.</Notice>
          <Notice intent="warning" actions={<Button size="sm">Reload</Button>}>
            The item changed while you edited. Your draft is kept.
          </Notice>
          <Notice intent="danger" actions={<Button size="sm">Retry</Button>}>
            Could not save the title: the board is read-only for you.
          </Notice>
        </div>
      </Section>

      <Section title="Tooltip and ConfirmDialog" testid="cat-overlays">
        <div class="cat-row">
          <Tooltip label="Command palette" shortcut="palette.open">
            <button type="button" class="ui-button" data-variant="secondary" data-size="sm" data-testid="cat-tooltip-target">
              Hover or focus me
            </button>
          </Tooltip>
          <Button size="sm" variant="ghost-destructive" testid="cat-confirm-open" onClick={() => setConfirm(true)}>
            Delete board…
          </Button>
          <Button size="sm" ref={(el) => (detailsTrigger = el)} testid="cat-details-open" aria-expanded={details()} onClick={() => setDetails(!details())}>
            Edit details…
          </Button>
        </div>
        {/* A small form in a popover, with a picker inside it: the picker's own layer is the popover's child. */}
        <Popover open={details()} anchor={() => detailsTrigger} role="dialog" label="Edit details" onClose={() => setDetails(false)} testid="cat-details">
          <div class="cat-popover-form">
            <Select
              label="Priority"
              value={detailsPriority()}
              onChange={setDetailsPriority}
              testid="cat-details-select"
              options={priorities.map((p) => ({ value: p, label: p === "none" ? "No priority" : (p[0]?.toUpperCase() ?? "") + p.slice(1), icon: () => <PriorityIcon priority={p} /> }))}
            />
            <IconButton label="Clear priority" icon={() => <CloseIcon />} shortcut="item.assign" testid="cat-details-clear" onClick={() => setDetailsPriority("none")} />
            {/* A destructive action that confirms: the dialog is the popover's child layer. */}
            <Button size="sm" variant="ghost-destructive" testid="cat-details-remove" onClick={() => setRemoveAsk(true)}>
              Remove…
            </Button>
            <output class="cat-label" data-testid="cat-removed">
              {removed()}
            </output>
            <ConfirmDialog
              open={removeAsk()}
              title="Remove the estimate?"
              action="Remove"
              destructive
              onConfirm={() => {
                setRemoved((n) => n + 1);
                setRemoveAsk(false);
              }}
              onCancel={() => setRemoveAsk(false)}
              testid="cat-remove-confirm"
            >
              The estimate is cleared from this task.
            </ConfirmDialog>
          </div>
        </Popover>
        <ConfirmDialog open={confirm()} title="Delete fleet-board?" action="Delete" destructive onConfirm={() => setConfirm(false)} onCancel={() => setConfirm(false)} testid="cat-confirm">
          Its 128 tasks and their history are deleted for good. Agents on it lose their membership.
        </ConfirmDialog>
      </Section>
    </main>
  );
}

const root = document.getElementById("catalogue");
if (root !== null) render(() => <Catalogue />, root);
