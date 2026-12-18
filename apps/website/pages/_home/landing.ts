import { mount } from "ilha";

import { coast } from "./coast";
import { Workflow } from "./workflow";

const initInstall = (
  tabs: HTMLButtonElement[],
  command: HTMLElement,
  button: HTMLButtonElement
): void => {
  const panel = command.closest<HTMLElement>("[role='tabpanel']");
  let reset: number;

  const select = (index: number): void => {
    const active = tabs[index];

    for (const [i, tab] of tabs.entries()) {
      const selected = i === index;

      tab.setAttribute("aria-selected", selected ? "true" : "false");
      tab.tabIndex = selected ? 0 : -1;
    }

    command.textContent = active.dataset.installCommand ?? "";

    if (panel) {
      panel.setAttribute("aria-labelledby", active.id);
    }

    button.textContent = "Copy";
    window.clearTimeout(reset);
  };

  for (const [index, tab] of tabs.entries()) {
    tab.addEventListener("click", () => select(index));
    tab.addEventListener("keydown", (event) => {
      let next = index;

      if (event.key === "ArrowRight") {
        next = (index + 1) % tabs.length;
      } else if (event.key === "ArrowLeft") {
        next = (index - 1 + tabs.length) % tabs.length;
      } else if (event.key === "Home") {
        next = 0;
      } else if (event.key === "End") {
        next = tabs.length - 1;
      } else {
        return;
      }

      event.preventDefault();
      select(next);
      tabs[next].focus();
    });
  }

  button.hidden = false;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(command.textContent ?? "");
      button.textContent = "Copied";
    } catch {
      window.getSelection()?.selectAllChildren(command);
      button.textContent = "Copy manually";
    }

    window.clearTimeout(reset);
    reset = window.setTimeout(() => {
      button.textContent = "Copy";
    }, 2000);
  });
};

// Blume swaps pages without reloading the document.
document.addEventListener("astro:page-load", () => {
  const host = document.querySelector("#workflow [data-ilha]");

  if (!host) {
    return;
  }

  const hero = document.querySelector<HTMLElement>(".farol .hero");

  if (hero) {
    document.addEventListener("astro:before-swap", coast(hero), { once: true });
  }

  const dispose = mount(host, Workflow, { hydrate: true });

  document.addEventListener("astro:before-swap", dispose, { once: true });

  const tabs = [
    ...document.querySelectorAll<HTMLButtonElement>(
      "#install-tabs [data-install-tab]"
    ),
  ];

  const button = document.querySelector<HTMLButtonElement>("#copy-install");
  const command = document.querySelector<HTMLElement>("#install-command");

  if (tabs.length && button && command) {
    initInstall(tabs, command, button);
  }
});
