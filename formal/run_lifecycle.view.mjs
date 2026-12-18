// Chart labels for formal/run_lifecycle.tla, in the words of someone running Herder.
const live = new Set(["starting", "working", "resuming"]);

function run(v, r) {
  const w = v.worker[r];
  if (w === "idle") return "not dispatched";
  if (v.verifier === r) return "being verified";
  if (live.has(w)) return w === "resuming" ? "resuming" : "working";
  if (v.receipt[r].verdict !== "none") return `verified, checks ${v.receipt[r].verdict}`;
  if (v.owner !== r) return "superseded";
  return w === "finished" ? "finished, awaiting verify" : "ended without a completed turn";
}

export const title = "Protected work orders on one checkout";

export const state = (v) => ({ "Work order A": run(v, "A"), "Work order B": run(v, "B") });

export const group = (v) => {
  const labels = ["A", "B"].map((r) => run(v, r));
  if (labels.some((l) => l.startsWith("verified"))) return "verified";
  if (labels.some((l) => l === "working" || l === "resuming" || l === "being verified")) return "busy";
  return "idle";
};

export const colors = { verified: "teal", busy: "orange", idle: "blue" };

export const step = (action, from, to) => {
  const touched = (x) =>
    from.worker[x] !== to.worker[x] || from.verifier === x || to.verifier === x ||
    JSON.stringify(from.receipt[x]) !== JSON.stringify(to.receipt[x]);
  const r = ["A", "B"].find(touched) ?? "A";
  switch (action) {
    case "Dispatch":
      return to.worker[r] === "ended" ? `you dispatch ${r} and its launch fails` : `you dispatch ${r}`;
    case "WorkerConfirmed":
      return null;
    case "WorkerFinishes":
      return `${r}'s Codex turn completes`;
    case "WorkerEnds":
      return `${r}'s worker fails or is stopped`;
    case "Resume":
      return `you resume ${r}`;
    case "VerifyStarts":
      return `you verify ${r}`;
    case "VerifyEnds":
      if (from.receipt[r].verdict !== "none") return `verify overwrites ${r}'s receipt`;
      return to.receipt[r].verdict === "none"
        ? `verify finds ${r} not ready or not verifiable`
        : `the checks ${to.receipt[r].verdict} and the receipt is saved`;
    case "Done":
      return null;
    default:
      return action;
  }
};
