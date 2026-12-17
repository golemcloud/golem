// Managed hosting and pricing for /cloud.
import { urls } from "./site";

const workloadBody = `I'd like to discuss a Golem Cloud deployment.\n\nWorkload and expected volume:\nTarget launch date:\nMeasured compute, memory and filesystem usage (if available):\nPeak capacity and retention needs:\nSupport and deployment requirements:\n`;
export const contact = {
  label: "Discuss your workload",
  href: `mailto:sales@golem.cloud?subject=Planning%20a%20Golem%20Cloud%20workload&body=${encodeURIComponent(workloadBody)}`,
};
const guide = "https://learn.golem.cloud/v1.6/deploy/golem-cloud";

export const meta = {
  title: "Golem Cloud — Managed hosting and pricing",
  description:
    "A secure, scalable cloud for untrusted apps. Set permissions, recover interrupted work and scale idle compute to zero. Explore the Developer Preview and planned pricing.",
};
export const hero = {
  eyebrow: "Golem Cloud",
  heading: "A secure cloud",
  finish: "for untrusted apps.",
  lead: "Run software written by you or your AI. You set the permissions. Golem enforces them, recovers interrupted work and scales idle compute to zero. We run the servers.",
  guide,
};
export const lifecycle = [
  {
    label: "Upload",
    time: "09:00",
    status: "Active",
    state: "3 invoices",
    compute: "Processing",
    copy: "A third invoice arrives. A function checks the upload and sends it to the customer’s account actor.",
  },
  {
    label: "Go idle",
    time: "Overnight",
    status: "Suspended",
    state: "3 invoices",
    compute: "0 CPU · 0 RAM",
    copy: "Golem unloads the actor. Its history stays in storage without a running server for this account.",
  },
  {
    label: "Return",
    time: "Next month",
    status: "Active",
    state: "4 invoices",
    compute: "Processing",
    copy: "The next invoice wakes the same actor. It adds the new invoice to the three it already remembers.",
  },
];

export const benefits = [
  {
    title: "Scale one account at a time.",
    body: "Give each account its own actor. Busy accounts can run in parallel while quiet ones release their compute. Each keeps its own memory and files, often enough to skip a separate database.",
    label: "See the programming model",
    href: "https://learn.golem.cloud/v1.6/what-is-golem",
  },
  {
    title: "Control what code can do.",
    body: "Give an AI-written importer access to one invoice. Deny outbound HTTP before you run it. Even if the code tries to send a copy elsewhere, the runtime blocks the request.",
    label: "Set permissions",
    href: "https://learn.golem.cloud/v1.6/concepts/permissions",
  },
  {
    title: "Recover interrupted work.",
    body: "If a server fails halfway through a report, Golem reuses recorded results as the actor resumes. For a payment still in flight, use a provider that honors idempotency keys.",
    label: "See how recovery works",
    href: "https://learn.golem.cloud/v1.6/concepts/durable-execution",
  },
];
export const offers = [
  {
    id: "preview",
    badge: "Available now",
    name: "Developer Preview",
    price: "Free",
    priceNote: "during Developer Preview",
    description: "For evaluating Golem, trying integrations, and building prototypes.",
    features: [
      "Managed execution for your apps and agents",
      "Deploy with the Golem CLI",
      "Community help on Discord",
    ],
    note: "Resource limits apply. Contact us to check capacity for your workload.",
    cta: { label: "Deploy a test app", href: guide },
    emphasized: true,
  },
  {
    id: "paid",
    badge: "Planned",
    name: "Usage-based Cloud",
    price: "Rates to come",
    priceNote: "paid service is not available yet",
    description:
      "Planning a production deployment? Talk with us about your workload and requirements.",
    features: [
      "Planned pricing for compute, memory, and filesystem usage",
      "Launch date and commercial terms to be announced",
      "Discuss capacity, deployment, and support needs",
    ],
    note: "A dollar estimate needs the rates and terms for paid Cloud.",
    cta: contact,
    emphasized: false,
  },
];
export const previewNotice = {
  heading: "For evaluation and prototypes only",
  body: "No SLA or data-retention guarantee. Workload data may be deleted.",
  link: { label: "Preview terms", href: "/legal/#preview" },
};
export const resources = {
  eyebrow: "The planned pricing model",
  heading: "What happens when your app goes quiet?",
  lead: "A suspended actor uses zero CPU and RAM. Its saved state remains in storage. We plan to price Cloud around four measures of active use. Rates and retention terms will follow.",
  items: [
    {
      name: "Compute",
      unit: "GCU",
      description:
        "One Golem Compute Unit measures one million units of WebAssembly fuel. The work per request depends on your code.",
    },
    {
      name: "Active memory",
      unit: "GiB-seconds",
      description: "Allocated memory multiplied by active time.",
    },
    {
      name: "Active durable filesystem",
      unit: "GiB-months",
      description: "Space allocated to an actor’s files, measured while the actor is active.",
    },
    {
      name: "Active scratch filesystem",
      unit: "GiB-months",
      description: "Temporary space allocated during a fresh run, measured while it is active.",
    },
  ],
  states: [
    {
      label: "While active",
      body: "Your code consumes compute as it runs. Memory and file allocation still count during a network wait if the actor stays active.",
    },
    {
      label: "While idle or suspended",
      body: "These four meters stop. An actor can be a month old and have only minutes of active time. Preview data has no retention guarantee.",
    },
  ],
};
export const budget = {
  eyebrow: "Plan your workload",
  heading: "How much work does one account do?",
  lead: "Try a typical month of invoice uploads, report requests and quiet periods. Two customers with the same number of invoices can use different amounts of compute.",
  steps: [
    {
      number: "01",
      title: "Run a sample",
      body: "Exercise the code paths and payload sizes you expect to run. Separate active work from time spent suspended.",
    },
    {
      number: "02",
      title: "Measure active use",
      body: "Record GCU, active memory, file usage and scratch space. Include expected monthly volume and peak capacity.",
    },
    {
      number: "03",
      title: "Discuss the production requirements",
      body: "Share your measurements, launch timing, retention needs, and support or private-deployment requirements. Rates and paid availability remain unannounced.",
    },
  ],
  example: {
    heading: "Memory usage example",
    calculation: "256 MiB × 10,000 active seconds = 2,500 GiB-seconds",
    body: "An account actor holds 256 MiB for 10,000 active seconds across the month. Time spent suspended adds nothing to this calculation. Measure compute separately in GCU.",
  },
  externalCosts:
    "Golem Cloud runs your app. Budget separately for model APIs and other services billed through your provider accounts.",
  cta: contact,
  secondary: { label: "Ask in the community", href: urls.discord },
};
export const deployment = {
  heading: "Need to run Golem yourself?",
  options: [
    {
      title: "Self-host the runtime",
      body: "Operate Golem on your own infrastructure. You supply the compute, storage, and operations. The repository contains the software license and setup instructions.",
      link: { label: "Explore deployment options", href: "https://learn.golem.cloud/v1.6/deploy" },
    },
    {
      title: "Plan a private deployment",
      body: "The packaged Cloud On-Prem offer is planned. Discuss your cloud, Kubernetes, support, and security requirements with us.",
      link: {
        label: "Discuss private deployment",
        href: "mailto:sales@golem.cloud?subject=Private%20Golem%20deployment",
      },
    },
  ],
};
export const faq = {
  heading: "Pricing questions",
  items: [
    {
      question: "Can I run an app I built for just one event?",
      answer:
        "Yes. Use a separate deployment for the event. Give the app only the data and permissions it needs. When the event ends, remove the public route. Delete the stored data separately. During Preview, use disposable test data only.",
    },
    {
      question: "Is the Preview a permanent free tier?",
      answer:
        "No. The managed service is free during Developer Preview for evaluation and prototyping. A permanent free production allowance has not been announced. Paid availability, rates, and included quantities will be published when defined.",
    },
    {
      question: "What happens when I reach a resource limit?",
      answer:
        "Monthly compute or call limits can suspend an actor or cause a fresh invocation to fail. Memory or file limits can block allocations or writes. Account limits can reject creation of additional resources. Contact us to confirm the limits that apply to your Cloud workload.",
    },
    {
      question: "Can resource limits set a maximum monthly bill?",
      answer:
        "No. Resource limits and application quotas are not a whole-bill spending cap. In the 1.6 metering model, monthly memory and filesystem usage are measured without a corresponding monthly runtime cap. Application quotas govern operations your code explicitly reserves; they do not automatically cap model-provider invoices.",
    },
    {
      question: "How do the memory and filesystem units work?",
      answer:
        "A GiB is 1,073,741,824 bytes. Memory is allocated GiB multiplied by active seconds. Filesystem usage is allocated space multiplied by active time, normalized to a 730-hour month. The 1.6 usage API labels these binary-based quantities GB-seconds and GB-month. Usage is reported by UTC calendar month.",
    },
    {
      question: "What do I need before planning a production launch?",
      answer:
        "Paid Golem Cloud is not available yet. Discuss your expected volume, measured resource usage, peak capacity, retention, and support requirements with us. A production budget will need published rates and commercial terms. Preview has no SLA or retention guarantee and must not be used for production workloads.",
    },
  ],
};
export const closing = {
  heading: "Put a test app online.",
  body: "Sign in with GitHub, review a deployment plan and publish a sample counter with the Golem CLI. Use disposable test data during Developer Preview.",
  primary: { label: "Follow the Cloud guide", href: guide },
  secondary: contact,
};
