import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { PlayTogether, PlayTogetherWatcherRows, type PlayTogetherProps } from "./PlayTogether";

const props = (overrides: Partial<PlayTogetherProps> = {}): PlayTogetherProps => ({
  capability: { supported: true },
  pending: false,
  watchers: [
    { snapshotId: "w1", nickname: "Ana", granted: false, availability: "available" },
    { snapshotId: "w2", nickname: "Bia", granted: true, availability: "pending" },
  ],
  onGrant: vi.fn(async () => undefined),
  onRevoke: vi.fn(async () => undefined),
  onGrantAll: vi.fn(async () => []),
  onOpen: vi.fn(async () => undefined),
  onRefresh: vi.fn(async () => undefined),
  ...overrides,
});

describe("PlayTogether share control", () => {
  it("keeps authorization accessible when the Mac service is stopped", () => {
    const status = (ojd_running: boolean) => renderToStaticMarkup(createElement(PlayTogether, props({
      capability: { supported: true, ojd_running },
    })));
    expect(status(false)).toContain("OpenJoystickDriver: parado");
    expect(status(false)).not.toContain("disabled");
    expect(status(true)).toContain("OpenJoystickDriver: em execução");
  });
  it("offers installation only for a missing Mac driver, without granting access", () => {
    const render = (needs_ojd: boolean) => renderToStaticMarkup(createElement(PlayTogether, props({
      capability: { supported: false, needs_ojd }, onCheckDriver: async () => false,
    })));
    expect(render(true)).toContain("Baixar OpenJoystickDriver");
    expect(render(true)).toContain("Verificar instalação");
    expect(render(true)).not.toContain("Autorizar todos");
    expect(render(false)).not.toContain("Baixar OpenJoystickDriver");
  });
  it("fails closed when unavailable and renders no permission UI or action", () => {
    const html = renderToStaticMarkup(createElement(PlayTogether, props({
      capability: { supported: false, reason: "Indisponível neste modo." },
    })));
    expect(html).toContain("disabled");
    expect(html).toContain("Indisponível neste modo.");
    expect(html).not.toContain("Autorizar todos");
    expect(html).not.toContain("Acesso autorizado");
  });

  it("defaults to no grant and renders only the provided sanitized watcher names", () => {
    const html = renderToStaticMarkup(createElement(PlayTogether, props()));
    expect(html).toContain("Play Together");
    expect(html).not.toContain("role=\"dialog\"");
    expect(html).not.toContain("Ana");
    expect(props().onGrant).not.toHaveBeenCalled();
    const rows = renderToStaticMarkup(createElement(PlayTogetherWatcherRows, {
      watchers: props().watchers, onToggle: vi.fn(),
    }));
    expect(rows).toContain("Autorizar Ana");
    expect(rows).toContain("Remover acesso de Bia");
    expect(rows).toContain("disabled=\"\"");
    expect(rows).toContain("Aguardando conexão");
  });

  it("opens no dialog while native state is pending", () => {
    const html = renderToStaticMarkup(createElement(PlayTogether, props({ pending: true })));
    expect(html).toContain("Aguardando o estado do recurso nativo.");
    expect(html).not.toContain("role=\"dialog\"");
  });
});
