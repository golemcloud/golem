import { learn, site, urls } from "./site";
import { cases } from "./use-cases";

export const navigation = [
  ["Demo", "#demo"],
  ["Platform", "#platform"],
  ["Use cases", "/use-cases/"],
  ["Cloud", "/cloud/"],
  ["Docs", urls.docs],
  ["Blog", "/blog/"],
];

export const hero = {
  title: site.title,
  label: "Golem application cloud",
  headline: ["A cloud for", "every app,", "whoever wrote it."],
  description:
    "Run apps and AI agents on Golem. Scale to zero mid-job and pick up where you left off. Golem enforces the permissions you set, even for AI-written code.",
  intro:
    "Your whole app can scale to zero halfway through a job and pick up where it left off. Golem enforces the permissions you set, even if AI wrote every line.",
  primary: "Start building",
  secondary: "Try the demo",
  alt: "The Golem mascot holds a floating orange cube above the mountains.",
};

export const demo = {
  label: "Interactive simulation",
  title: "Your AI built a spending tracker.",
  finish: "You set the rules.",
  intro: "Let the tracker look up exchange rates. Block uploads to other sites.",
  name: "Spending tracker",
  month: "October",
  total: "Total spending",
  categories: [
    ["Groceries", 460],
    ["Travel", 350],
    ["Home", 280],
    ["Other", 150],
  ] as const,
  cap: "Monthly budget",
  remaining: "left",
  exceeded: "over budget",
  states: [
    {
      title: "Resume a report",
      label: "Report suspended",
      rates: { recorded: 1.08, live: 1.24 },
      copy: "The report paused after looking up the exchange rate. The rate has since changed. Which one will the tracker use when it resumes?",
      action: "Resume →",
      reset: "Replay ↺",
      result: {
        label: "Report complete",
        copy: "The report resumed with the original rate. Golem recorded the reply, so even a crash wouldn’t force a second lookup.",
        links: [
          {
            text: "Simulate a crash",
            href: `${urls.tracker}#optional-exercise--interrupt-a-report`,
          },
          {
            text: "Can a request repeat?",
            href: `${learn}/concepts/durable-execution#execution-guarantees`,
          },
        ],
      },
    },
    {
      title: "Block an upload",
      label: "Permissions",
      lines: [
        ["Read sample.csv", "Allowed"],
        ["Upload to another site", "Denied"],
      ],
      copy: "You’ve allowed the tracker to contact only the exchange rate provider. Try sending sample data to another site.",
      action: "Try upload →",
      reset: "Reset ↺",
      result: {
        label: "Upload blocked",
        lines: [
          ["Read sample.csv", "Allowed"],
          ["Data sent", "0 bytes"],
        ],
        copy: "Golem blocked the upload before any data reached the other site. The rule lives outside the app, where its code can’t change it.",
        links: [
          {
            text: "Test the policy locally",
            href: `${urls.tracker}#prove-golem-blocks-the-upload`,
          },
        ],
      },
    },
    {
      title: "Leave it for a month",
      label: "Suspended",
      lines: [
        ["Statements", "3 saved"],
        ["Active compute", "0 CPU · 0 RAM"],
      ],
      copy: "Golem unloads the idle tracker. All three statements stay in storage while the app uses zero CPU and RAM.",
      action: "Return →",
      reset: "Go idle ↺",
      result: {
        label: "Back online",
        lines: [
          ["Statements", "Aug · Sep · Oct"],
          ["Active compute", "Running"],
        ],
        copy: "Reopen the tracker and all three statements are there. Golem starts the app again for you.",
      },
    },
    {
      title: "Add a budget",
      label: "New feature",
      lines: [],
      copy: "Ask your coding agent to add a $1,500 monthly budget. All three months of spending are still there. Try changing the limit.",
    },
  ],
};

export const model = {
  label: "The programming model",
  title: "A whole app from two building blocks.",
  intro:
    "Each actor runs in its own durable WebAssembly virtual machine. Each function call gets a fresh VM.",
  policy: "Golem enforces your permissions.",
  permissions: `${learn}/concepts/permissions`,
  wait: {
    title: "Wait weeks for approval. Continue on the next line of code.",
    copy: "Your coding agent can write the whole workflow in one actor method. Golem can unload the actor while it waits, then resume the method with its local variables intact. When the agent adds a step, there’s no separate checkpoint code to keep in sync.",
  },
  blocks: [
    {
      kind: "actor",
      title: "Stateful actors",
      copy: "An actor is an object with methods, private memory and its own filesystem. It keeps its state between calls, even when it scales to zero.",
      caption: "Three calls, one actor",
      link: "Explore actors",
      href: `${learn}/concepts/agents`,
    },
    {
      kind: "function",
      title: "Stateless functions",
      copy: "Each function call starts with fresh, private memory. Independent calls can run in parallel.",
      caption: "Three calls, three fresh sandboxes",
      link: "Explore functions",
      href: `${learn}/concepts/tools`,
    },
  ],
};

export const uses = {
  label: "What you can build",
  title: "An app for one person, one project or one afternoon.",
  intro:
    "An app can have its own database, run scheduled jobs and still scale to zero when it’s idle.",
  personal: `${learn}/workloads#personal-apps`,
  items: cases.flatMap(({ label, home }) => (home ? [{ label, ...home }] : [])),
};

export const operations = {
  label: "Deployment and operations",
  title: "Your app can outlive",
  emphasis: "the chat that built it.",
  intro:
    "Golem makes deployment and operations so simple, even the coding agent that built your app can take care of it.",
  deploy: "Build and deploy in one command",
  href: `${learn}/how-to-guides/common/golem-deploy`,
  access: "Restrict deployment to a test environment",
  accessHref: `${learn}/cli/permissions#scope-a-builder-to-one-environment`,
  guides: [
    {
      title: "Let jobs finish on their version",
      copy: "Existing actors can keep running on their current version. New actors start on the release you deploy. You choose when to update the others.",
      href: `${learn}/develop/updating`,
      icon: "versions",
    },
    {
      title: "Trace a bug through recorded calls",
      copy: "Give your coding agent access to an actor’s execution history. It can use the recorded results and errors to find the cause and test a fix.",
      href: `${learn}/debug`,
      icon: "search",
    },
    {
      title: "Roll back without rebuilding",
      copy: "Restore a previous release for new actors in one command. Existing actors keep their code and data.",
      href: `${learn}/how-to-guides/common/golem-rollback`,
      icon: "rollback",
    },
  ],
};

export const start = {
  label: "Get started",
  title: "What will you run?",
  copy: "Run Golem locally with one binary. Host it yourself or let Golem Cloud run the servers for you.",
  promptLabel: "Build a spending tracker with AI",
  promptHint:
    "Paste this into your coding agent to run the tracker locally with sample data. Check for a blocked upload, $260 left in October and all three statements intact.",
  prompt: `Follow ${urls.tracker} to build the TypeScript tracker locally with sample data only. Block outbound HTTP and give the household actor read-only access to the CSV. Import three months, confirm October’s $1,240 total and test the blocked upload. Add a $1,500 budget and verify $260 remains with all three months intact. For the optional recovery exercise, allow only the local rate provider, recheck the blocked upload and verify the interrupted report returns €1,148.15.`,
  quick: "Run the local quickstart",
  copyButton: "Copy prompt",
  copied: "Copied!",
  fallback: "Copy the selected prompt.",
  languages: ["TypeScript", "Effect", "Rust", "Go", "Scala", "MoonBit"],
  paths: [
    ["Self-host", `${learn}/deploy`],
    ["Golem Cloud", "/cloud/"],
    ["GitHub", urls.github],
    ["Discord", urls.discord],
  ],
};
