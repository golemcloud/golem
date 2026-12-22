import { z } from "zod";
import { defineAgent, method } from "@golemcloud/golem-ts-sdk";

// Module initialization awaits host HTTP when the agent environment names a URL. Without one,
// metadata discovery evaluates the same module without host work.
const startupUrl = process.env.STARTUP_URL;
const startupMarker =
  startupUrl === undefined
    ? "no-startup-url"
    : await (await fetch(startupUrl)).text();

export const StartupHttpAgent = defineAgent({
  name: "StartupHttpAgent",
  id: { name: z.string() },
  methods: {
    marker: method({ input: {}, returns: z.string() }),
    // Keeps the agent running while the stub holds `/hold`, so a test can crash it mid-call.
    hold: method({ input: {}, returns: z.string() }),
  },
});

export const StartupHttpAgentImpl = StartupHttpAgent.implement({
  init: () => ({}),
  methods: {
    async marker() {
      return startupMarker;
    },
    async hold() {
      if (startupUrl === undefined) {
        throw new Error("STARTUP_URL is not set");
      }
      return await (await fetch(new URL("/hold", startupUrl))).text();
    },
  },
});
