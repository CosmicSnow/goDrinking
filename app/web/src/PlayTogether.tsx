import { useEffect, useRef, useState } from "react";
import "./play-together.css";
import type { GamepadCapability } from "./api";

const OJD_DOWNLOAD = "https://gitlab.com/api/v4/projects/xte%2Fopenjoystickdriver%2FOpenJoystickDriver/packages/generic/OpenJoystickDriver/0%2E8%2E0/OpenJoystickDriver-0%2E8%2E0-macOS%2Edmg";
const DRIVER_FAILURE = "Não foi possível iniciar o OpenJoystickDriver. Abra o app em Aplicativos, confira as permissões e tente autorizar de novo.";

export interface PlayTogetherWatcher {
  snapshotId: string;
  nickname: string;
  granted: boolean;
  availability: "available" | "pending" | "unavailable";
}

export interface PlayTogetherProps {
  capability: GamepadCapability;
  onCheckDriver?: () => Promise<boolean>;
  pending: boolean;
  watchers: PlayTogetherWatcher[];
  onGrant: (watcherId: string) => Promise<void>;
  onRevoke: (watcherId: string) => Promise<void>;
  /** Aplicação atômica na camada nativa para o snapshot elegível, nunca em loop no UI. */
  onGrantAll: (watcherIds: string[]) => Promise<{ snapshot_id: string; error: string | null }[]>;
  onOpen: () => Promise<void>;
  onRefresh: () => Promise<void>;
}

/** Rows are split for markup-level tests; product entry remains PlayTogether only. */
export function PlayTogetherWatcherRows({
  watchers, busyIds, busyAll, onToggle,
}: {
  watchers: PlayTogetherWatcher[];
  busyIds?: ReadonlySet<string>;
  busyAll?: boolean;
  onToggle: (id: string, grant: boolean) => void;
}) {
  return <ul className="play-together-list">
    {watchers.map((watcher) => {
      const rowBusy = busyAll || busyIds?.has(watcher.snapshotId) || watcher.availability !== "available";
      return <li key={watcher.snapshotId}>
        <span><strong>{watcher.nickname}</strong><small>{watcher.availability === "available" ? watcher.granted ? "Autorizado" : "Sem acesso" : watcher.availability === "pending" ? "Aguardando conexão" : "Indisponível"}</small></span>
        <button type="button" disabled={rowBusy} aria-label={`${watcher.granted ? "Remover acesso de" : "Autorizar"} ${watcher.nickname}`} onClick={() => onToggle(watcher.snapshotId, !watcher.granted)}>{busyIds?.has(watcher.snapshotId) ? "Aguarde…" : watcher.granted ? "Remover" : "Autorizar"}</button>
      </li>;
    })}
    {!watchers.length ? <li className="play-together-empty">Nenhum espectador nesta sala.</li> : null}
  </ul>;
}

export function PlayTogether({
  capability,
  onCheckDriver,
  pending,
  watchers,
  onGrant,
  onRevoke,
  onGrantAll,
  onOpen,
  onRefresh,
}: PlayTogetherProps) {
  const [open, setOpen] = useState(false);
  const [busyIds, setBusyIds] = useState<Set<string>>(new Set());
  const [busyAll, setBusyAll] = useState(false);
  const [message, setMessage] = useState("");
  const trigger = useRef<HTMLButtonElement>(null);
  const dialog = useRef<HTMLDivElement>(null);
  const eligible = watchers.filter((w) => w.availability === "available" && !w.granted).map((w) => w.snapshotId).slice(0, 8);
  const blocked = !capability.supported || pending;

  const close = (): void => {
    setOpen(false);
    requestAnimationFrame(() => trigger.current?.focus());
  };
  useEffect(() => {
    if (!open) return;
    dialog.current?.querySelector<HTMLElement>("button:not(:disabled)")?.focus();
    const onKey = (event: KeyboardEvent): void => {
      if (event.key === "Escape") close();
      if (event.key !== "Tab" || !dialog.current) return;
      const items = [...dialog.current.querySelectorAll<HTMLElement>("button:not(:disabled)")];
      if (!items.length) return;
      if (event.shiftKey && document.activeElement === items[0]) { event.preventDefault(); items[items.length - 1]?.focus(); }
      else if (!event.shiftKey && document.activeElement === items[items.length - 1]) { event.preventDefault(); items[0]?.focus(); }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [open]);

  const runOne = async (id: string, grant: boolean): Promise<void> => {
    if (blocked || busyAll || busyIds.has(id)) return;
    setBusyIds((old) => new Set(old).add(id));
    setMessage(grant && capability.ojd_running === false ? "Iniciando OpenJoystickDriver em segundo plano…" : "");
    try {
      await (grant ? onGrant : onRevoke)(id);
      await onRefresh();
      setMessage(grant ? "Acesso autorizado." : "Acesso removido.");
    } catch (error) {
      setMessage(error instanceof Error && error.message === "ojd unavailable"
        ? DRIVER_FAILURE : "Não foi possível atualizar este acesso. Tente novamente.");
    } finally {
      setBusyIds((old) => { const next = new Set(old); next.delete(id); return next; });
    }
  };
  const grantSnapshot = async (): Promise<void> => {
    if (blocked || busyAll || busyIds.size || !eligible.length) return;
    setBusyAll(true);
    setMessage(capability.ojd_running === false ? "Iniciando OpenJoystickDriver em segundo plano…" : "");
    try {
      const results = await onGrantAll([...eligible]);
      await onRefresh();
      const failures = results.filter((result) => result.error);
      setMessage(failures.some((result) => result.error === "ojd unavailable") ? DRIVER_FAILURE : failures.length
        ? `Falha para: ${failures.map((result) => watchers.find((w) => w.snapshotId === result.snapshot_id)?.nickname ?? "espectador").join(", ")}.`
        : "Acesso autorizado para os espectadores disponíveis neste momento.");
    } catch {
      setMessage("Não foi possível autorizar todos. Confira a lista e tente novamente.");
    } finally {
      setBusyAll(false);
    }
  };
  const openPanel = async (): Promise<void> => {
    if (blocked || busyAll) return;
    setOpen(true);
    setBusyAll(true);
    setMessage("");
    try {
      await onOpen();
    } catch (error) {
      setMessage(error === "ojd unavailable"
        ? "Abra o OpenJoystickDriver, confira as permissões e atualize a lista."
        : "Não foi possível carregar a lista de espectadores.");
    } finally {
      setBusyAll(false);
    }
  };

  if (capability.needs_ojd && onCheckDriver) {
    return <details className="driver-guide">
      <summary>Play Together · Configurar controle no Mac</summary>
      <p>O OpenJoystickDriver faz o controle do seu amigo aparecer como um novo controle neste Mac. Só quem transmite precisa instalar. Para assistir ou só compartilhar vídeo, pule esta etapa.</p>
      <ol>
        <li>Baixe e abra o arquivo .dmg do projeto oficial.</li>
        <li>Arraste o OpenJoystickDriver para Aplicativos e abra o app. Siga as instruções de permissão do macOS.</li>
        <li>Verifique a instalação e abra Play Together antes de convidar o jogador.</li>
      </ol>
      <button type="button" className="btn primary" onClick={async () => {
        try {
          const { openUrl } = await import("@tauri-apps/plugin-opener");
          await openUrl(OJD_DOWNLOAD);
          setMessage("Confira os downloads do navegador.");
        } catch { setMessage("Não foi possível abrir o navegador. Copie o endereço para baixar: " + OJD_DOWNLOAD); }
      }}>Baixar OpenJoystickDriver 0.8.0</button>
      <button type="button" className="btn ghost" onClick={async () => {
        try {
          if (!await onCheckDriver()) setMessage("Ainda não encontrei o app em Aplicativos. Confira se você o arrastou para lá.");
        } catch { setMessage("Não consegui verificar a instalação. Tente de novo."); }
      }}>Verificar instalação</button>
      <p role="status">{message}</p>
    </details>;
  }

  return (
    <>
      <button ref={trigger} type="button" className="play-together-trigger" disabled={blocked || busyAll} aria-haspopup="dialog" aria-expanded={open} onClick={() => void openPanel()}>
        Play Together
        {capability.ojd_running !== undefined && <small className="ojd-status" data-running={capability.ojd_running}>
          OpenJoystickDriver: {capability.ojd_running ? "em execução" : "parado"}
        </small>}
      </button>
      {!capability.supported ? <p className="play-together-hint">{capability.reason || "Este modo não está disponível neste dispositivo."}</p> : null}
      {pending ? <p className="play-together-hint" role="status">Aguardando o estado do recurso nativo.</p> : null}
      {open && !blocked ? (
        <div className="play-together-backdrop" onMouseDown={(e) => { if (e.target === e.currentTarget) close(); }}>
          <section ref={dialog} className="play-together-dialog" role="dialog" aria-modal="true" aria-labelledby="play-together-title" aria-describedby="play-together-help">
            <header><div><h2 id="play-together-title">Play Together</h2><p id="play-together-help">Escolha quem pode usar o recurso. Novos espectadores não recebem acesso automaticamente.</p></div><button type="button" className="play-together-close" aria-label="Fechar" onClick={close}>×</button></header>
            {capability.ojd_running !== undefined && <p className="ojd-status" data-running={capability.ojd_running} role="status">
              {capability.ojd_running ? "OpenJoystickDriver em execução." : "OpenJoystickDriver parado. Ao autorizar um jogador, o goDrinking vai iniciá-lo em segundo plano."}
            </p>}
            <p>Quem já assistia precisa voltar a assistir. Peça que cliquem em “Enviar controle” antes de autorizar.</p>
            <button type="button" disabled={busyAll || busyIds.size > 0} onClick={() => void openPanel()}>Atualizar espectadores{capability.ojd_running !== undefined ? " e status" : ""}</button>
            <PlayTogetherWatcherRows watchers={watchers} busyIds={busyIds} busyAll={busyAll || pending} onToggle={(id, grant) => void runOne(id, grant)} />
            <footer><p role="status" aria-live="polite">{message}</p><button type="button" disabled={blocked || busyAll || busyIds.size > 0 || !eligible.length} onClick={() => void grantSnapshot()}>{busyAll ? "Autorizando…" : "Autorizar todos"}</button></footer>
          </section>
        </div>
      ) : null}
    </>
  );
}
