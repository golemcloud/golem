export const Planner = defineAgent({
  name: 'PlannerAgent',
  id: { topic: z.string() },
  methods: { plan: method({ input: {}, returns: Plan }) },
}).implement({
  init: ({ id }) => ({ topic: id.topic }),
  methods: {
    async plan() {
      // wait for a typed result from a Rust ResearchAgent:
      const research = await ResearchAgent.upsert(this.topic) //@
      const facts = await research.gather() //@
      // send now, without waiting for a result:
      const slack = await SlackAgent.upsert('ops') //@
      await slack.post.trigger(facts.summary) //@
      // discover agents, their methods, and available tools:
      const types = await reflection.getAllAgentTypes() //@
      const agents = types.map((a) => //@
        `${a.name}: ${a.methods.map((m) => m.name).join(', ')}`) //@
      const toolTypes = await reflection.getAllToolTypes() //@
      const tools = toolTypes.map((t) => t.name) //@
      return { facts, agents, tools }
    },
  },
})
