@agentDefinition()
trait PlannerAgent extends BaseAgent:
  class Id(val topic: String)
  def plan(): Future[Plan]

@agentImplementation()
final class PlannerAgentImpl(topic: String) extends PlannerAgent:
  def plan(): Future[Plan] =
    for
      // wait for a typed result from a Rust ResearchAgent:
      researcher <- ResearchAgentClient.upsert(topic) //@
      facts <- researcher.gather() //@
      // send now, without waiting for a result:
      slack <- SlackAgentClient.upsert("ops") //@
      _ <- slack.post.trigger(facts.summary) //@
      // discover agents, their methods, and available tools:
      types <- Reflection.getAllAgentTypes() //@
    yield
      val agents = types.orThrow.map: a => //@
        s"${a.name}: ${a.methods.map(_.name).mkString(", ")}" //@
      val tools = Reflection.getAllToolTypes().orThrow.map(_.name) //@
      Plan(facts, agents, tools)
