/// <reference types="vite/client" />

import { useSyncExternalStore } from "react";

function trackWidth(notify: () => void) {
  window.addEventListener("resize", notify);
  return () => window.removeEventListener("resize", notify);
}

// Only the network-denied fixture bundle is built in this Vite mode.
export function QaFixtureLabel({ orb = false }: { orb?: boolean }) {
  if (import.meta.env.MODE !== "workbuddy-fixture") return null;
  return <FixtureLabel orb={orb} />;
}

function FixtureLabel({ orb }: { orb: boolean }) {
  const width = useSyncExternalStore(trackWidth, () => window.innerWidth);
  return (
    <div
      role="note"
      aria-label="合成 QA 测试数据，非真实余额"
      style={{
        background: "#8b2544",
        color: "#fff",
        font: orb ? "700 10px/12px system-ui" : "700 12px/16px system-ui",
        textAlign: "center",
        whiteSpace: "nowrap",
        padding: orb ? "1px 4px" : "4px 6px",
        ...(orb ? {
          position: "fixed",
          zIndex: 50,
          top: 2,
          left: "50%",
          transform: "translateX(-50%)",
          borderRadius: 5,
          pointerEvents: "none",
        } : {}),
      }}
    >
      {orb ? "合成 QA" : `合成 QA · 非真实余额 · ${width} CSS px`}
    </div>
  );
}
