// Loaded before all tests, by bunfig.toml: they get a temporary folder of their own. What a file that several test
// files import asks for after its tests is done after the first of them, while the others still need the folder.
// `bun test` keeps Ctrl+C for itself, so after that the next run removes the folder.
import { afterAll } from "bun:test";
import { useOwnTemp } from "../../../scripts/own-temp.ts";

afterAll(useOwnTemp());
