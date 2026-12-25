// Runs in a thread of its own, so that reading memory takes no time from the writes that are being timed.
// The first message names the process. Each message is answered with the most own memory that it and its
// children had since the message before, in MiB.
import { readTreeRssMB } from "./common.ts";
declare const self: Worker;
let pid = 0;
let peakMB = 0;
const look = () => {
  peakMB = Math.max(peakMB, readTreeRssMB(pid).ownMB);
};
/** The system stops a process from getting memory while it counts what it has, which takes long at 17 GB. */
const lookNowAndThen = () => {
  const at = performance.now();
  look();
  setTimeout(lookNowAndThen, Math.max(60, 20 * (performance.now() - at)));
};
self.onmessage = (e: MessageEvent<number>) => {
  if (pid === 0) {
    pid = e.data;
    lookNowAndThen();
  }
  look();
  postMessage(peakMB);
  peakMB = 0;
};
