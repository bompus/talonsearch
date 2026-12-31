/** Page entrypoint: loads one engine arm and measures it. Kept apart from the arm files so their sizes stay engine sizes, not harness sizes. */
import type { Arm } from "./arm.ts";
import { measureIn } from "./measure.ts";

const file = new URLSearchParams(location.search).get("arm") ?? "";
const { arm } = (await import(`./${file}`)) as { arm: Arm };
measureIn(arm);
