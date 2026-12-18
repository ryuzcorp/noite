import { parallax } from "./parallax";

// Three 800 × 380 planes (sky and sea, islands, lighthouse), then the
// stars' light on black so they can drift without moving the moon.
const width = 800;
const height = 380;
const starHeight = 230;
const horizon = 268;

const flock = [
  [0, 0],
  [14, -5],
  [26, 3],
  [38, -9],
  [52, 4],
] as const;

const birds = (ctx: CanvasRenderingContext2D, time: number): void => {
  ctx.fillStyle = "#0a1a2c";

  // Space the flocks so one is always over the bay. Each enters off the
  // right edge and disappears into the deep blue well before wrapping.
  for (let group = 0; group < 3; group += 1) {
    const distance = (time * 13 + group * 310 + 345) % 930;
    const lead = width + 10 - Math.floor(distance);
    const level = 179 + 24 * Math.sin(group * 4 + time * 0.19);

    for (const [offset, rise] of flock) {
      const x = lead + offset;

      if (x < 300 || x > width + 4) {
        continue;
      }

      const y = Math.round(level + rise + 5 * Math.sin(time + offset / 18));
      const flap = Math.sin(time * 8 + offset);
      ctx.fillRect(x, y, 1, 1);

      for (let wing = 1; wing <= 4; wing += 1) {
        const tip = y - Math.round(Math.sin(wing * 0.65) + wing * flap * 0.65);
        ctx.fillRect(x - wing, tip, 1, 1);
        ctx.fillRect(x + wing, tip, 1, 1);
      }
    }
  }
};

const water = (
  ctx: CanvasRenderingContext2D,
  image: HTMLImageElement,
  time: number
): void => {
  // Phase-shift pairs of rows in the reflection, not the shore or the rocks.
  for (let y = horizon; y < height; y += 2) {
    const swell = Math.sin(time * 1.8 + y * 0.41);
    const ripple = Math.sin(time * 2.4 - y * 1.13);
    const shift = Math.round(3 * swell + 2 * ripple);
    ctx.drawImage(image, 250 + shift, y, 440, 2, 250, y, 440, 2);
  }
};

const paintPlane = (
  ctx: CanvasRenderingContext2D,
  image: HTMLImageElement,
  index: number
): void => {
  const top = index * height;
  ctx.clearRect(0, 0, ctx.canvas.width, height);
  ctx.drawImage(image, 0, top, width, height, 0, 0, width, height);
  // Reflect the outermost trees into the extra 24px of canvas so pointer
  // movement reveals more coastline instead of a gap at the right edge.
  ctx.save();
  ctx.translate(width, 0);
  ctx.scale(-1, 1);
  ctx.drawImage(image, width - 24, top, 24, height, -24, 0, 24, height);
  ctx.restore();
};

const animate = (
  hero: HTMLElement,
  image: HTMLImageElement,
  canvases: HTMLCanvasElement[]
): (() => void) | undefined => {
  const [back, middle, front] = canvases.map((canvas) =>
    canvas.getContext("2d")
  );

  if (!(back && middle && front)) {
    return undefined;
  }

  back.drawImage(image, 0, 0, width, height, 0, 0, width, height);
  paintPlane(middle, image, 1);
  paintPlane(front, image, 2);
  const stopGlide = parallax(hero, middle.canvas, front.canvas);
  const start = performance.now();

  const draw = (): void => {
    const time = (performance.now() - start) / 1000;
    const drift = (time / 3) % width;
    back.drawImage(image, 0, 0, width, starHeight, 0, 0, width, starHeight);
    back.globalCompositeOperation = "lighter";

    for (let x = -drift; x < width; x += width) {
      back.drawImage(
        image,
        0,
        3 * height,
        width,
        starHeight,
        x,
        0,
        width,
        starHeight
      );
    }

    back.globalCompositeOperation = "source-over";
    birds(back, time);
    water(back, image, time);
  };

  draw();
  hero.dataset.playing = "";
  const timer = window.setInterval(draw, 1000 / 12);

  return () => {
    window.clearInterval(timer);
    stopGlide();
    delete hero.dataset.playing;
  };
};

export const coast = (hero: HTMLElement): (() => void) => {
  const motion = matchMedia("(prefers-reduced-motion: no-preference)");
  const image = new Image();
  const canvases = [...hero.querySelectorAll("canvas")];
  let stop: (() => void) | undefined;
  let visible = false;

  const sync = (): void => {
    if (!(visible && motion.matches && !document.hidden)) {
      stop?.();
      stop = undefined;

      return;
    }

    if (!image.src) {
      image.src = "/farol-sky.webp";
    } else if (image.naturalWidth && image.complete) {
      stop ??= animate(hero, image, canvases);
    }
  };

  const observer = new IntersectionObserver(([entry]) => {
    visible = entry.isIntersecting;
    sync();
  });

  image.addEventListener("load", sync);
  observer.observe(hero);
  motion.addEventListener("change", sync);
  document.addEventListener("visibilitychange", sync);

  return () => {
    observer.disconnect();
    image.removeEventListener("load", sync);
    motion.removeEventListener("change", sync);
    document.removeEventListener("visibilitychange", sync);
    stop?.();
  };
};
