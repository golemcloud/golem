import { learn, site, urls } from "./site";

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
  description: site.description,
  intro:
    "Run apps for a million people or just twelve this Saturday. Even if AI wrote every line, Golem enforces the permissions you set and resumes work after a crash.",
  primary: "Start building",
  secondary: "Try the demo",
  alt: "The Golem mascot holds a floating orange cube above the mountains.",
};

export const demo = {
  label: "Interactive example",
  title: "Your AI built a spending tracker.",
  finish: "You set the rules.",
  intro:
    "Your household budgets in dollars and travels in Europe. You want October’s spending in euros and the balance on a $1,500 budget. Who gets to see your statement?",
  name: "Spending tracker",
  month: "October",
  total: "Total spending",
  categories: [
    ["Groceries", 460],
    ["Travel", 350],
    ["Home", 280],
    ["Other", 150],
  ] as const,
  wake: {
    label: "Back online",
    lines: [
      ["Statements", "Aug · Sep · Oct"],
      ["Active compute", "Running"],
    ],
    copy: "Opening the tracker wakes the same actor. August, September and October are all here, with no server for you to restart.",
  },
  cap: "Monthly budget",
  remaining: "left",
  exceeded: "over budget",
  states: [
    {
      title: "Block an upload",
      copy: "You let your AI deploy to a test environment. The tracker tries to upload your statement. Golem blocks it. The rule lives outside the app, where its code can’t change it.",
      label: "Golem policy",
      lines: [
        ["Read sample.csv", "Allowed"],
        ["Upload to another site", "Blocked"],
      ],
    },
    {
      title: "Interrupt the report",
      copy: "Now allow just the rate provider. The server crashes and the rate changes. Golem finishes the report with the rate it recorded before the crash.",
      link: {
        text: "Could a checkout charge twice?",
        href: `${learn}/concepts/durable-execution#execution-guarantees`,
      },
      label: "Dollars per euro",
      rates: { recorded: 1.08, live: 1.24 },
      lines: [],
    },
    {
      title: "Leave it for a month",
      canWake: true,
      copy: "The tracker can recover after losing its server. That’s why Golem can release its CPU and memory between visits. Your statements stay in storage.",
      label: "Suspended",
      lines: [
        ["Statements", "3 saved"],
        ["Active compute", "0 CPU · 0 RAM"],
      ],
    },
    {
      title: "Add a budget",
      copy: "Ask your coding agent to add a monthly budget. All three months of spending are still there. Try changing the limit.",
      label: "New feature",
      lines: [],
    },
  ],
};

export const model = {
  label: "The programming model",
  title: "A whole app from two building blocks.",
  intro:
    "Two guests share one ticket to Saturday’s workshop. One arrives at nine. The other comes after lunch.",
  blocks: [
    {
      title: "Functions start fresh.",
      copy: "Each scan runs a function. It asks the ticket actor to admit a guest, returns the answer and exits.",
      link: "See how permissions work",
      href: `${learn}/concepts/permissions`,
    },
    {
      title: "Actors remember.",
      copy: "One actor keeps count for each ticket. Golem can unload it and restore the count from stored history on the next scan.",
      link: "Explore durable execution",
      href: `${learn}/concepts/durable-execution`,
    },
  ],
  moments: [
    { time: "9 am", action: "First scan", result: "1 of 2 admitted", detail: "Function ends" },
    {
      time: "Noon",
      action: "Actor unloaded",
      result: "1 of 2 admitted",
      detail: "0 CPU · 0 RAM",
      idle: true,
    },
    { time: "1 pm", action: "Second scan", result: "2 of 2 admitted", detail: "Function ends" },
  ],
  payoff: "When the desk goes quiet, the whole app can scale to zero compute.",
  work: "This app needs no separate database or recovery code. On Golem Cloud, neither you nor your coding agent has servers to manage.",
  next: "What happens on a third scan?",
  href: "/use-cases/#disposable",
};

export const uses = {
  label: "What you can build",
  title: "One app for a million people. Or one per person.",
  intro: "At five minutes of setup per app, a million apps would take over 80,000 hours.",
  personal: `${learn}/workloads#personal-apps`,
  items: [
    [
      "Distributed services",
      "Give each device an actor that remembers readings across disconnects.",
      `${learn}/workloads#distributed-services`,
    ],
    [
      "Long-running workflows",
      "Wait weeks for an approval and resume the same workflow.",
      `${learn}/workloads#long-running-workflows`,
    ],
    [
      "AI agents",
      "An actor keeps the conversation going after a crash. You decide which files the agent can read and which APIs it can call.",
      `${learn}/concepts/harnesses`,
    ],
  ],
};

export const operations = {
  label: "Deployment and operations",
  title: "Your app can outlive",
  emphasis: "the chat that built it.",
  intro: "Preview changes, then",
  deploy: "build and deploy in one command",
  href: `${learn}/how-to-guides/common/golem-deploy`,
  access: "You can limit your coding agent to a",
  target: "test environment",
  accessHref: `${learn}/cli/permissions#scope-a-builder-to-one-environment`,
  guides: [
    {
      title: "Update safely",
      copy: "Extend the cancellation window for new bookings. By default, existing bookings stay on the version they started with.",
      href: `${learn}/develop/updating`,
      icon: "calendar",
    },
    {
      title: "Trace a failure",
      copy: "Missing a confirmation email? A new agent with access can check for the mail service’s reply in the same history Golem uses for recovery.",
      href: `${learn}/debug`,
      icon: "search",
    },
    {
      title: "Roll back",
      copy: "Restore a previous release for new bookings without rebuilding the app or rewinding your data.",
      href: `${learn}/how-to-guides/common/golem-rollback`,
      icon: "rollback",
    },
  ],
};

export const start = {
  label: "Get started",
  title: "What will you run?",
  copy: "Run Golem locally with one binary. Host it yourself or let us run your app.",
  promptLabel: "Build a sample spending tracker with AI",
  promptHint:
    "Paste this into your coding agent to build the tracker on your computer with sample data.",
  prompt: `Follow ${urls.tracker} to build the TypeScript tracker locally with sample data only. Block outbound HTTP and give the household actor read-only access to the CSV. Import three months, confirm October’s $1,240 total and test the blocked upload. Add a $1,500 budget and verify $260 remains with all three months intact. For the optional recovery exercise, allow only the local rate provider, recheck the blocked upload and verify the interrupted report returns €1,148.15.`,
  quick: "Run the recovery tutorial",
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
