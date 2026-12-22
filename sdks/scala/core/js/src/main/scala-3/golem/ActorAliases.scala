package golem

export golem.{BaseAgent as BaseActor, AgentMethodProxy as ActorMethodProxy}

object ActorSyntax {
  extension (actor: BaseActor) {
    def actorId: AgentId  = actor.agentId
    def actorType: String = actor.agentType
  }
}
