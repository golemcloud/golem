package toolstreaming

import golem.{BaseAgent, HostApi}
import golem.host.PermissionsApi
import golem.host.PermissionsApi.*
import golem.runtime.annotations.*

import scala.concurrent.duration.*
import scala.concurrent.{ExecutionContext, Future}

/** Runs the shared permission-card scenario with the typed Scala API. */
@agentDefinition()
trait ScalaPermissionCardAgent extends BaseAgent {
  class Id(val name: String)
  def scenario(target: String): Future[List[String]]
  def staleScope(target: String): Future[List[String]]
  def sendTemplate(target: String): Future[List[String]]
}

/** Observes from the callee side; its agent type has no initial card permissions. */
@agentDefinition()
trait ScalaPermissionCardTarget extends BaseAgent {
  class Id(val name: String)
  def selfAgentId(): Future[String]
  def inspectAllowed(): Future[Boolean]
  def expiringCardCount(): Future[Int]
  def deriveFromWalletError(): Future[String]
  def walletKinds(): Future[String]
  def lentScopeExpiry(): Future[Option[Long]]
  // Generated RPC clients copy signature types without the imports of this
  // file, so card types are fully qualified here.
  def receiveTemplate(card: golem.host.PermissionsApi.PolymorphicPermissionCard): Future[List[String]]
  def receiveConcrete(card: golem.host.PermissionsApi.PermissionCard): Future[Boolean]
}

object PermissionCardKinds {
  def kind(entry: WalletCard): String =
    entry match {
      case WalletCard.Concrete(_) => "concrete"
      case WalletCard.Template(_) => "template"
      case WalletCard.Scope(_)    => "scope"
    }

  /** Runs `f` on each item after the previous call completed, so the host calls keep their order. */
  def sequentially[A, B](items: List[A])(f: A => Future[B])(implicit ec: ExecutionContext): Future[List[B]] =
    items.foldLeft(Future.successful(List.empty[B]))((done, item) => done.flatMap(results => f(item).map(results :+ _)))
}

@agentImplementation()
final class ScalaPermissionCardTargetImpl(name: String) extends ScalaPermissionCardTarget {
  private implicit val ec: ExecutionContext = golem.concurrent.Implicits.global
  import PermissionCardKinds.sequentially

  private def withWallet[A](f: List[WalletCard] => Future[A]): Future[A] =
    PermissionsApi.wallet().flatMap { cards =>
      f(cards).andThen { case _ => cards.foreach(_.card.release()) }
    }

  override def selfAgentId(): Future[String] =
    HostApi.getSelfMetadata().map(_.agentId.toString)

  override def inspectAllowed(): Future[Boolean] =
    withWallet(cards => sequentially(cards)(_.card.inspect()).map(_.exists(_.isRight)))

  override def expiringCardCount(): Future[Int] =
    withWallet(cards => sequentially(cards)(_.card.expiresAt).map(_.count(_.nonEmpty)))

  override def walletKinds(): Future[String] =
    withWallet(cards => Future.successful(cards.map(PermissionCardKinds.kind).sorted.mkString(",")))

  override def lentScopeExpiry(): Future[Option[Long]] =
    withWallet(_.collectFirst { case WalletCard.Scope(scope) => scope } match {
      case Some(scope) => scope.expiresAt.map(_.map(_.seconds))
      case None        => Future.successful(None)
    })

  override def receiveTemplate(card: PolymorphicPermissionCard): Future[List[String]] =
    for {
      parents   <- card.parents
      inspected <- card.inspect()
    } yield {
      card.release()
      List(s"received-parents=${parents.size}", s"received-inspect=${inspected.isRight}")
    }

  override def receiveConcrete(card: PermissionCard): Future[Boolean] = {
    card.release()
    Future.successful(true)
  }

  override def deriveFromWalletError(): Future[String] = {
    val grant = PatternGrant("card", "*", "*", "inspect", "*")
    PermissionsApi.deriveFromWallet(Bounds(lowerPositive = List(grant))).map {
      case Left(error) => error.getClass.getSimpleName
      case Right(card) =>
        card.release()
        "derived"
    }
  }
}

@agentImplementation()
final class ScalaPermissionCardAgentImpl(name: String) extends ScalaPermissionCardAgent {
  private implicit val ec: ExecutionContext = ExecutionContext.global
  import PermissionCardKinds.sequentially

  private def isInspectGrant(grant: PatternGrant): Boolean =
    grant.className == "card" && grant.verb == "inspect" && grant.resourceId == "*"

  private def unwrap[A](step: String, result: Either[PermissionError, A]): A =
    result.fold(error => throw new IllegalStateException(s"$step failed: $error"), identity)

  /** The scope card of the last scenario, kept to show that it goes stale. */
  private var keptScope: Option[ScopeCard] = None

  override def staleScope(target: String): Future[List[String]] = {
    val scope = keptScope.getOrElse(throw new IllegalStateException("run the scenario first"))
    PermissionsApi
      .deriveScope(List(scope), Bounds.empty)
      .flatMap { parent =>
        ScalaPermissionCardTargetClient
          .upsert(target)
          .flatMap(_.inspectAllowed.withScopeCard(scope)())
          .map(allowed => s"attach=$allowed")
          .recover { case error => s"attach-failed=${String.valueOf(error.getMessage).contains("denied")}" }
          .map(attach => (parent, attach))
      }
      .map { case (parent, attach) =>
        scope.release()
        keptScope = None
        List(
          attach,
          s"stale-parent=${parent.left.map(_.getClass.getSimpleName)}",
          s"released=${!scope.isPresent}"
        )
      }
  }

  /** The wallet entries with their card ids. The caller owns the returned cards. */
  private def walletWithIds(): Future[List[(WalletCard, CardId)]] =
    PermissionsApi.wallet().flatMap(cards => sequentially(cards)(_.card.id).map(cards.zip(_)))

  private def walletHas(id: CardId): Future[Boolean] =
    walletWithIds().map { entries =>
      entries.foreach(_._1.card.release())
      entries.exists(_._2 == id)
    }

  /** The wallet entry that grants `card:inspect`; every other entry is released. */
  private def rootEntry(): Future[WalletCard] =
    PermissionsApi.wallet().flatMap { wallet =>
      sequentially(wallet)(_.card.inspect()).map { views =>
        val (roots, others) =
          wallet.zip(views).partition(_._2.exists(_.lowerPositive.exists(isInspectGrant)))
        others.foreach(_._1.card.release())
        roots.drop(1).foreach(_._1.card.release())
        roots.headOption.map(_._1).getOrElse(throw new IllegalStateException("no card:inspect card in the wallet"))
      }
    }

  override def sendTemplate(target: String): Future[List[String]] =
    rootEntry().flatMap {
      case WalletCard.Template(template) =>
        for {
          remote   <- ScalaPermissionCardTargetClient.upsert(target)
          received <- remote.receiveTemplate(template)
          kinds    <- remote.walletKinds()
        } yield received ++ List(s"sent-moved=${!template.isPresent}", s"receiver-kinds=$kinds")
      case other =>
        other.card.release()
        Future.successful(List(s"root-kind=${PermissionCardKinds.kind(other)}"))
    }

  override def scenario(target: String): Future[List[String]] =
    for {
      entry       <- rootEntry()
      rootKind     = PermissionCardKinds.kind(entry)
      root         = entry.card
      rootView    <- root.inspect()
      inspectGrant = unwrap("inspect root", rootView).lowerPositive
                       .find(isInspectGrant)
                       .getOrElse(throw new IllegalStateException("the root card does not grant card:inspect"))
      inspectOnly  = Bounds(lowerPositive = List(inspectGrant))

      // 1. Derive a card from the wallet. 2. Inspect it.
      derived     <- PermissionsApi.deriveFromWallet(inspectOnly).map(unwrap("deriveFromWallet", _))
      derivedView <- derived.inspect().map(unwrap("inspect derived", _))

      // 3. Derive a child with a lifespan.
      child            <- derived.derive(inspectOnly, Some(Lifespan(1.hour))).map(unwrap("derive child", _))
      derivedId        <- derived.id
      childParent      <- (child match {
                            case PersistentCard.Concrete(card) => card.parents.map(_ == List(derivedId))
                            case PersistentCard.Template(_)   => Future.successful(false)
                          })
      childExpiresAt   <- child.expiresAt
      derivedExpiresAt <- derived.expiresAt
      childExpiry       = childExpiresAt.nonEmpty && derivedExpiresAt.isEmpty

      // These concrete bounds produce concrete children. The host labels the
      // result; a template parent alone does not determine the child's kind.
      template = entry match {
                   case WalletCard.Template(card) => card
                   case other                     =>
                     throw new IllegalStateException(s"the root card is ${PermissionCardKinds.kind(other)}")
                 }
      self            <- HostApi.getSelfMetadata()
      selfHolder       = Holder.Agent(self.agentId)
      lifespans        = List(2.hours, 1.hour, 3.hours)
      timed           <- sequentially(lifespans)(l =>
                           template.derive(inspectOnly, Some(Lifespan(l))).map(unwrap(s"derive $l child", _))
                         )
      templateId      <- template.id
      timedParents    <- sequentially(timed)(_.parents)
      templateDerived  = timedParents.forall(_ == List(templateId))
      timedIds        <- sequentially(timed)(_.id)
      shortExpiry     <- timed(1).expiresAt
      _               <- sequentially(timed)(card => card.install(selfHolder).map(unwrap("install timed child", _)))
      installedWallet <- walletWithIds()
      (children, rest) = installedWallet.partition(e => timedIds.contains(e._2))
      _                = rest.foreach(_._1.card.release())
      childKinds       = children.map(e => PermissionCardKinds.kind(e._1)).sorted.mkString(",")
      timedRoots       = children.sortBy(e => timedIds.indexOf(e._2)).map(_._1.card)

      // 4. Derive a scope card and send it with awaited RPC calls.
      scope <- PermissionsApi.deriveScope(List(root), inspectOnly).map(unwrap("deriveScope", _))

      // A scope card expires with its earliest root card, also for the callee:
      // the roots are a card without expiry and the cards with 2h, 1h and 3h
      // lifespans, in this order, so neither the first nor the last expiring
      // root is the earliest.
      expiringScope       <- PermissionsApi
                               .deriveScope(root :: timedRoots, inspectOnly)
                               .map(unwrap("deriveScope expiring", _))
      expiringScopeExpiry <- expiringScope.expiresAt
      scopeExpiry          = shortExpiry.nonEmpty && expiringScopeExpiry == shortExpiry

      remote        <- ScalaPermissionCardTargetClient.upsert(target)
      targetAgentId <- remote.selfAgentId()
      before        <- remote.inspectAllowed()
      perCall       <- remote.inspectAllowed.withScopeCard(scope)()
      byDefault     <- remote.withDefaultScopeCard(scope).inspectAllowed()
      after         <- remote.inspectAllowed()
      scopeUsable   <- (if (scope.isPresent) scope.inspect().map(_.isRight) else Future.successful(false))
      deniedDerive  <- remote.deriveFromWalletError()
      kindsPlain    <- remote.walletKinds()
      kindsLent     <- remote.walletKinds.withScopeCard(scope)()
      lentExpiry    <- remote.lentScopeExpiry.withScopeCard(expiringScope)()
      lentNoExpiry  <- remote.lentScopeExpiry.withScopeCard(scope)()

      // 5. Install a card on another agent.
      holder          = Holder.Agent(
                          golem.AgentId
                            .parse(targetAgentId)
                            .fold(error => throw new IllegalStateException(s"parse target agent ID failed: $error"), identity)
                        )
      installed      <- child.install(holder)
      targetExpiring <- remote.expiringCardCount()
      targetInspect  <- remote.inspectAllowed()

      // 6. Revoke a card and check the returned count and the lost authority.
      selfHeld       <- derived.derive(inspectOnly).map(unwrap("derive self-held", _))
      grandchild     <- selfHeld.derive(inspectOnly).map(unwrap("derive grandchild", _))
      selfHeldId     <- selfHeld.id
      selfInstalled  <- selfHeld.install(selfHolder)
      heldBefore     <- walletHas(selfHeldId)
      selfWallet     <- walletWithIds()
      mine            = {
                          val (held, rest) = selfWallet.partition(_._2 == selfHeldId)
                          rest.foreach(_._1.card.release())
                          held.drop(1).foreach(_._1.card.release())
                          held.headOption.map(_._1)
                        }
      selfKind        = mine.map(PermissionCardKinds.kind)
      revoked        <- (mine match {
                          case Some(WalletCard.Concrete(card)) => card.revoke().map(Some(_))
                          case Some(other)                     =>
                            other.card.release()
                            Future.successful(Some(Left(PermissionError.NotPermitted("not a concrete card"))))
                          case None => Future.successful(None)
                        })
      heldAfter      <- walletHas(selfHeldId)

      // Revoking the parent of the card installed on the target removes the
      // target's authority.
      parentRevoked       <- derived.revoke()
      targetInspectAfter  <- remote.inspectAllowed()
      targetExpiringAfter <- remote.expiringCardCount()

      // 7. Negative cases.
      movedChild      <- child.inspect().transform(result =>
                           scala.util.Success(result.failed.toOption.exists(_.isInstanceOf[IllegalStateException]))
                         )
      mismatchCard    <- PermissionsApi
                           .deriveFromWallet(
                             Bounds(lowerPositive = List(inspectGrant.copy(recipient = "nobody@invalid.example")))
                           )
                           .map(unwrap("derive mismatch card", _))
      mismatch        <- mismatchCard.install(holder)
      rootScopeExpiry <- scope.expiresAt
      childrenRevoked <- sequentially(children.map(_._1)) {
                           case WalletCard.Concrete(card) => card.revoke()
                           case other                     =>
                             other.card.release()
                             Future.successful(Left(PermissionError.NotPermitted("not a concrete card")))
                         }
    } yield {
      derived.release()
      root.release()
      expiringScope.release()
      keptScope = Some(scope)
      grandchild.release()
      List(
        s"root-kind=$rootKind",
        s"derived-inspect=${derivedView.lowerPositive == List(inspectGrant)}",
        s"child-parent=$childParent",
        s"child-expiry=$childExpiry",
        s"template-derive=$templateDerived",
        s"template-children=$childKinds",
        s"scope-expiry=$scopeExpiry",
        s"root-scope-expiry=$rootScopeExpiry",
        s"before=$before",
        s"per-call=$perCall",
        s"default=$byDefault",
        s"after=$after",
        s"scope-usable=$scopeUsable",
        s"denied-derive=$deniedDerive",
        s"kinds-plain=$kindsPlain",
        s"kinds-lent=$kindsLent",
        s"lent-expiry=${lentExpiry.nonEmpty && lentExpiry == shortExpiry.map(_.seconds)}",
        s"lent-no-expiry=$lentNoExpiry",
        s"installed=${installed.isRight}",
        s"target-expiring=$targetExpiring",
        s"target-inspect=$targetInspect",
        s"self-installed=${selfInstalled.isRight}",
        s"held-before=$heldBefore",
        s"self-held-kind=$selfKind",
        s"revoked=$revoked",
        s"held-after=$heldAfter",
        s"parent-revoked=$parentRevoked",
        s"target-inspect-after-revoke=$targetInspectAfter",
        s"target-expiring-after-revoke=$targetExpiringAfter",
        s"moved-child=$movedChild",
        s"mismatch=${mismatch.left.map(_.getClass.getSimpleName)}",
        s"children-revoked=$childrenRevoked"
      )
    }
}

/** A user type named like a scoped call; the generated client must keep its meaning. */
final case class Scoped(value: String)
object Scoped {
  implicit val schema: zio.blocks.schema.Schema[Scoped] = zio.blocks.schema.Schema.derived
}

@agentDefinition()
trait ScalaScopedNameAgent extends BaseAgent {
  class Id(val name: String)
  def run(scoped: Scoped): Future[Scoped]
}

@agentImplementation()
final class ScalaScopedNameAgentImpl(name: String) extends ScalaScopedNameAgent {
  override def run(scoped: Scoped): Future[Scoped] = Future.successful(Scoped(s"$name:${scoped.value}"))
}
