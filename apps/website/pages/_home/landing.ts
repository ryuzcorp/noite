import { mount } from "ilha";

import { coast } from "./coast";
import { Workflow } from "./workflow";

const initCopy = (button: HTMLButtonElement, command: HTMLElement): void => {
  let reset: number;
  button.hidden = false;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(command.textContent);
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

  const button = document.querySelector<HTMLButtonElement>("#copy-install");
  const command = document.querySelector<HTMLElement>("#install-command");

  if (button && command) {
    initCopy(button, command);
  }
});
