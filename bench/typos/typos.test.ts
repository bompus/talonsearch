import { expect, test } from "bun:test";
import { misspellings } from "./texts.ts";

test("pairs each misspelled word with the word that was meant", () => {
  const { of, words } = misspellings(
    [
      "1;calender of evnts;calendar of events;;;;;;",
      "2;Calander 2024;calendar 2024;;;;;;",
      // Another number of words: which one is wrong is not clear.
      "3;searchengine list;search engine list;;;;;;",
      // Too short, and a digit in it.
      "4;teh c4t;the cats;;;;;;",
    ].join("\n"),
  );
  expect(of).toEqual(
    new Map([
      ["calendar", ["calender", "calander"]],
      ["events", ["evnts"]],
    ]),
  );
  expect([...words]).toEqual(["calendar", "events", "search", "engine", "list", "cats"]);
});
