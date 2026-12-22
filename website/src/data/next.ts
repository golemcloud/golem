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
    copy: "Reopen the tracker and all three statements are there. Golem starts the app again for you.",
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
        text: "What if the server crashes before the reply?",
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
  intro: "Each actor and each function call runs in its own WebAssembly sandbox.",
  policy: "Golem enforces the permissions you set for both.",
  permissions: `${learn}/concepts/permissions`,
  blocks: [
    {
      kind: "actor",
      title: "Stateful actors",
      copy: "An actor is an object with methods, private memory and its own filesystem. Its state survives crashes. You can even give it a shell.",
      caption: "Three calls, one actor",
      link: "Explore actors",
      href: `${learn}/concepts/agents`,
    },
    {
      kind: "function",
      title: "Stateless functions",
      copy: "A function starts each call with fresh, private memory. To keep data between calls, it can invoke a method on an actor.",
      caption: "Three calls, three fresh sandboxes",
      link: "Explore functions",
      href: `${learn}/concepts/tools`,
    },
  ],
  payoff: "Actors and functions scale to zero.",
  work: "An idle app can use zero CPU and RAM while its actors keep their state. Many apps need no separate database. Golem Cloud runs the servers for you.",
  next: "How scale to zero works",
  href: `${learn}/concepts/agent-lifecycle#active-and-suspended`,
};

export const uses = {
  label: "What you can build",
  title: "One app for a million people. Or one per person.",
  intro: "At five minutes of setup per app, a million apps would take over 80,000 hours.",
  personal: `${learn}/workloads#personal-apps`,
  items: [
    [
      "Web apps",
      "Finish a large export even after the user closes the tab.",
      `${learn}/workloads#existing-web-apps`,
    ],
    [
      "Distributed services",
      "Track thousands of devices, each with its own history.",
      `${learn}/workloads#distributed-services`,
    ],
    [
      "Long-running workflows",
      "Wait weeks for approval, then resume the same workflow.",
      `${learn}/workloads#long-running-workflows`,
    ],
    [
      "AI agents",
      "Let an agent review code without permission to change it.",
      `${learn}/concepts/harnesses`,
    ],
    [
      "Personal apps",
      "Run a private journal without managing a database.",
      `${learn}/workloads#personal-apps`,
    ],
    [
      "Disposable apps",
      "Ask AI to build a check-in app just for Saturday’s workshop.",
      `${learn}/workloads#temporary-apps`,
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
      copy: "Run versions side by side. New actors start on the version you deploy. You choose when to update existing actors.",
      href: `${learn}/develop/updating`,
      icon: "versions",
    },
    {
      title: "Fix bugs faster",
      copy: "Give your coding agent access to an actor’s execution log. It can use the recorded calls, results and errors to find and fix the bug.",
      href: `${learn}/debug`,
      icon: "search",
    },
    {
      title: "Roll back",
      copy: "Restore a previous release for new actors in one command. Existing actors keep their code and data.",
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
