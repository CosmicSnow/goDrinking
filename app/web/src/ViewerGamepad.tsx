import { useEffect, useRef, useState } from "react";
import { gamepadInput, gamepadWaitGrant } from "./api";
import { normalizeGamepad, startGamepadCapture, type GamepadCapture } from "./gamepad";

export function ViewerGamepad({ hosts }: { hosts: { id: string; nickname: string }[] }) {
  const [target, setTarget] = useState("");
  const [message, setMessage] = useState("");
  const active = useRef<GamepadCapture | null>(null);
  const attempt = useRef(0);

  function stop() {
    ++attempt.current;
    active.current?.stop();
    active.current = null;
    setTarget("");
    setMessage("Envio de controle encerrado.");
  }

  useEffect(() => {
    if (target && !hosts.some((host) => host.id === target)) stop();
  }, [hosts, target]);

  useEffect(() => {
    const blur = () => { if (target) stop(); };
    window.addEventListener("blur", blur);
    return () => window.removeEventListener("blur", blur);
  }, [target]);

  useEffect(() => () => {
    ++attempt.current;
    active.current?.stop();
  }, []);

  async function connect(host: string) {
    const epoch = ++attempt.current;
    try {
      const pad = Array.from(navigator.getGamepads?.() ?? []).find((p) => p && normalizeGamepad(p));
      if (!pad) {
        setMessage("Conecte um controle padrão, pressione um botão e tente novamente.");
        return;
      }
      setTarget(host);
      setMessage("Peça autorização em Play Together. Mantenha esta janela em foco.");
      const binding = await gamepadWaitGrant(host);
      if (attempt.current !== epoch) return;
      if (navigator.getGamepads()[pad.index]?.id !== pad.id) throw new Error();
      active.current = startGamepadCapture({
        index: pad.index,
        verifiedLease: () => binding, // Every submission is revalidated by the native viewer.
        send: (input, key) => gamepadInput(host, key, input),
        getGamepads: () => navigator.getGamepads(),
        visible: () => !document.hidden,
        focused: () => document.hasFocus(),
        scheduler: {
          setInterval: (tick, delay) => window.setInterval(tick, delay),
          clearInterval: (handle) => window.clearInterval(handle as number),
        },
        neutralOnStop: true,
        onStop: () => { if (attempt.current === epoch) stop(); },
      });
      if (!active.current) throw new Error();
      setMessage("Enviando controle. Sair desta janela interrompe o envio.");
    } catch {
      if (attempt.current !== epoch) return;
      setTarget("");
      setMessage("Confira o controle e a autorização. Se necessário, volte a assistir em H.264 após ativar Play Together.");
    }
  }

  return <div>
    {target ? <button type="button" className="btn ghost small" onClick={stop}>Parar controle</button>
      : hosts.map((host) => <button type="button" key={host.id} className="btn ghost small"
          onClick={() => void connect(host.id)}>Enviar controle para {host.nickname}</button>)}
    <p className="play-together-hint" role="status">{message}</p>
  </div>;
}
