// Loaded before all tests, by bunfig.toml. What a file that several test files import asks for after its
// tests is done after the first of them, while the others still need the folder.
import { afterAll } from "bun:test";
import { removeFolders } from "./folders.ts";

afterAll(removeFolders);
