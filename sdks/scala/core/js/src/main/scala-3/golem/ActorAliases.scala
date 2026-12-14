package golem

export golem.{BaseAgent as BaseActor, AgentMethodProxy as ActorMethodProxy}

object ActorSyntax {
  extension (actor: BaseActor) {
    def actorId: String   = actor.agentId
    def actorType: String = actor.agentType
    def actorName: String = actor.agentName
  }
}
