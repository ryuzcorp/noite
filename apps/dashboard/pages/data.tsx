// Data: D1 browsing/editing, read-only Durable Object inspection, and
// R2 browsing/upload/delete against production storage. Data views are
// production-only while per-target fleet storage is absent: preview grants
// and preview targets answer 403 `preview_data_shared`, rendered as the
// production-only notice, never as rows.

import * as stylex from "@stylexjs/stylex";
import { card, cardContent } from "coatx/card";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { atom } from "ilha";

import { DoPanel } from "./_data-do.tsx";
import { D1Panel } from "./_data-d1.tsx";
import { R2Panel } from "./_data-r2.tsx";
import { readSession } from "./_lib/store.ts";
import { Note, PageHeader, Subtle, Unpaired } from "./_ui.tsx";

const styles = stylex.create({
  stack: {
    display: "flex",
    flexDirection: "column",
    gap: "0.75rem",
  },
});

function DataPanels({ runnerUrl }: { runnerUrl: string }) {
  const projectInput = atom("");
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <Note title="Production data only">
        Data views address production storage. Until per-target fleet storage lands, preview grants
        and preview targets are refused — pair a production data grant to browse and edit.
      </Note>
      <section aria-label="Project" class={card()}>
        <div class={cardContent()}>
          <div class={stylex.attrs(styles.stack).class}>
            <label class={label()} for="data-project">
              Project id
            </label>
            <input
              id="data-project"
              class={input()}
              type="text"
              placeholder="project id"
              autocomplete="off"
              spellcheck={false}
              value={projectInput()}
              oninput={(event) => projectInput.set((event.target as HTMLInputElement).value)}
            />
            {projectInput().trim() === "" ? (
              <Subtle>Enter a project id — every section below reads it.</Subtle>
            ) : null}
          </div>
        </div>
      </section>
      {projectInput().trim() === "" ? null : (
        <div class={stylex.attrs(styles.stack).class}>
          <D1Panel
            key={`d1-${projectInput().trim()}`}
            runnerUrl={runnerUrl}
            projectId={projectInput().trim()}
          />
          <DoPanel
            key={`do-${projectInput().trim()}`}
            runnerUrl={runnerUrl}
            projectId={projectInput().trim()}
          />
          <R2Panel
            key={`r2-${projectInput().trim()}`}
            runnerUrl={runnerUrl}
            projectId={projectInput().trim()}
          />
        </div>
      )}
    </div>
  );
}

export default function DataPage() {
  const session = readSession();
  if (session === null) {
    return (
      <div class={stylex.attrs(styles.stack).class}>
        <PageHeader title="Data" description="D1, Durable Objects, and R2 on production storage." />
        <Unpaired what="Data views" />
      </div>
    );
  }
  return (
    <div class={stylex.attrs(styles.stack).class}>
      <PageHeader
        title="Data"
        description={`Runner ${session.runnerUrl} · grant ${session.grantId}`}
      />
      <DataPanels key={session.grantId} runnerUrl={session.runnerUrl} />
    </div>
  );
}
