import { urls } from "./site";

export const navigation = [
  ["Demo", "#demo"],
  ["Platform", "#platform"],
  ["Use cases", "/use-cases/"],
  ["Cloud", "/cloud/"],
  ["Docs", urls.docs],
  ["Blog", "/blog/"],
];

export const hero = {
  title: "Golem — A cloud for every app, whoever wrote it",
  label: "Golem application cloud",
  headline: ["A cloud for", "every app,", "whoever wrote it."],
  intro:
    "Run apps and agents written by you or your AI. Golem resumes your code after a crash and enforces the limits you set, even on code you’ve never read.",
  primary: "Start building",
  secondary: "Try the demo",
  alt: "The Golem mascot holds a floating orange cube above the mountains.",
};

export const demo = {
  label: "Interactive example",
  title: "Your AI built a spending tracker.",
  finish: "You set the rules.",
  intro:
    "You let a coding agent deploy to one project. You let the tracker read a statement and connect only to your exchange rate provider.",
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
      title: "Limit its access",
      copy: "The tracker tries to upload your statement to another site. Golem blocks the request. The rule lives outside the app, beyond the reach of its code.",
      label: "Golem policy",
      lines: [
        ["Read statement.csv", "Allowed"],
        ["Upload to another site", "Blocked"],
      ],
    },
    {
      title: "Interrupt the report",
      copy: "The server fails mid-report. Golem resumes on another machine using the recorded rate. A request still in flight can run again.",
      label: "Recovery",
      lines: [
        ["Recorded before crash", "$1.08 per euro"],
        ["Reused on restart", "$1.08 per euro"],
      ],
    },
    {
      title: "Leave it for a month",
      copy: "Golem unloads the waiting app’s virtual machine. Your transactions stay in storage while the app uses zero CPU and RAM.",
      label: "Suspended",
      lines: [
        ["Transactions", "Retained"],
        ["Active compute", "0 CPU · 0 RAM"],
      ],
    },
    {
      title: "Add a budget",
      copy: "Ask your agent to add a monthly limit. The app wakes up with the same transactions and a new feature. Try changing the budget.",
      label: "New feature",
      lines: [],
    },
  ],
};

export const model = {
  label: "The programming model",
  title: "A whole app from two building blocks.",
  intro:
    "An import function sends each bank statement’s transactions to the same household actor. It keeps them in durable memory, so the tracker needs no separate database.",
  blocks: [
    {
      title: "Actors remember.",
      copy: "Give each household, shopping cart or AI agent its own durable memory and files. For richer queries, run SQLite inside the actor.",
      visual: ["Balance", "Report", "Budget"],
      caption: "One household actor · same history",
    },
    {
      title: "Functions start fresh.",
      copy: "Each file gets a separate run of the import function. Use request handlers for HTTP and CLI tools for commands. Restrict what each tool can access.",
      visual: ["Aug.csv", "Sep.csv", "Oct.csv"],
      caption: "One import function · three runs",
    },
  ],
  links: [
    ["Explore durable execution", "https://learn.golem.cloud/v1.6/concepts/durable-execution"],
    ["See how permissions work", "https://learn.golem.cloud/v1.6/concepts/permissions"],
  ],
};

export const uses = {
  label: "What you can build",
  title: "One app per business. Or one per person.",
  intro:
    "When idle apps give up their compute, even software that one person opens once a month is worth keeping.",
  items: [
    [
      "Personal apps",
      "Give every customer a private dashboard with its own data and rules.",
      "https://learn.golem.cloud/v1.6/workloads#personal-apps",
    ],
    [
      "Distributed services",
      "Give each device an actor that remembers readings across disconnects.",
      "https://learn.golem.cloud/v1.6/workloads#distributed-services",
    ],
    [
      "Long-running workflows",
      "Wait weeks for an approval and resume the same workflow.",
      "https://learn.golem.cloud/v1.6/workloads#long-running-workflows",
    ],
    [
      "AI agents and tools",
      "Run agents that keep their context across failures. Set limits on the files, APIs and tools they can use.",
      "https://learn.golem.cloud/v1.6/concepts/harnesses",
    ],
  ],
};

export const start = {
  label: "Get started",
  title: "What will you run?",
  copy: "Start with one executable. Run Golem yourself or let us host your app.",
  promptLabel: "Build the tracker with AI",
  prompt:
    "Use the Golem documentation at https://learn.golem.cloud/v1.6/spending-tracker to build and run a local spending tracker with TypeScript. Use one durable instance per household. Serve a browser UI with sample spending of $460 for groceries, $350 for travel, $280 for home and $150 for other expenses. Grant file access but deny outbound HTTP in Golem. Test that Golem blocks an upload of dummy data to a local test server. Show the app, then add a monthly budget without losing data. Use only sample data and deploy only locally.",
  quick: "Run the recovery tutorial",
  copyButton: "Copy prompt",
  copied: "Copied!",
  fallback: "Copy the selected prompt.",
  languages: ["TypeScript", "Effect", "Rust", "Go", "Scala", "MoonBit"],
  paths: [
    ["Self-host", "https://learn.golem.cloud/v1.6/deploy"],
    ["Golem Cloud", "/cloud/"],
    ["GitHub", urls.github],
    ["Discord", urls.discord],
  ],
};
