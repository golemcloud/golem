package golem.tool

/** Selects an existing command output as a resource payload. */
sealed trait ResourcePayload
object ResourcePayload {
  case object Result                    extends ResourcePayload
  final case class Stream(name: String) extends ResourcePayload
}

/** The optional error name is a canonical command error case, not an alias. */
final case class ResourceReadSpec(payload: ResourcePayload, notFound: Option[String] = None)
