export const parallax = (
  hero: HTMLElement,
  middle: HTMLCanvasElement,
  front: HTMLCanvasElement
): (() => void) => {
  let frame: number | undefined;
  let lastMove = 0;
  let targetX = 0;
  let targetY = 0;
  let x = 0;
  let y = 0;

  const position = (): void => {
    middle.style.transform = `translate3d(${-x * 5}px, ${-y * 2}px, 0)`;
    front.style.transform = `translate3d(${-x * 18}px, ${-y * 8}px, 0)`;
  };

  const glide = (now: number): void => {
    const ease = 1 - Math.exp(-Math.max(0, now - lastMove) / 210);
    lastMove = now;
    x += (targetX - x) * ease;
    y += (targetY - y) * ease;

    if (Math.abs(targetX - x) + Math.abs(targetY - y) < 0.0005) {
      x = targetX;
      y = targetY;
      frame = undefined;
    } else {
      frame = requestAnimationFrame(glide);
    }

    position();
  };

  const aim = (nextX: number, nextY: number): void => {
    targetX = nextX;
    targetY = nextY;

    if (frame === undefined) {
      lastMove = performance.now();
      frame = requestAnimationFrame(glide);
    }
  };

  const center = (): void => {
    aim(0, 0);
  };

  const onMove = (event: PointerEvent): void => {
    if (event.pointerType !== "mouse") {
      return;
    }

    const rect = hero.getBoundingClientRect();

    if (rect.width === 0 || rect.height === 0) {
      return;
    }

    aim(
      Math.min(
        1,
        Math.max(-1, (2 * (event.clientX - rect.left)) / rect.width - 1)
      ),
      Math.min(
        1,
        Math.max(-1, (2 * (event.clientY - rect.top)) / rect.height - 1)
      )
    );
  };

  hero.addEventListener("pointermove", onMove);
  hero.addEventListener("pointerleave", center);
  hero.addEventListener("pointercancel", center);
  window.addEventListener("blur", center);

  return () => {
    if (frame !== undefined) {
      cancelAnimationFrame(frame);
      frame = undefined;
    }

    hero.removeEventListener("pointermove", onMove);
    hero.removeEventListener("pointerleave", center);
    hero.removeEventListener("pointercancel", center);
    window.removeEventListener("blur", center);
    middle.style.transform = "";
    front.style.transform = "";
  };
};
