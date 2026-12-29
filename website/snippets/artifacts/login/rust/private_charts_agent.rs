#[agent_definition(serial = true,
  mount = "/private/{team}", auth = true)]
pub trait PrivateChartsAgent {
  fn new(team: String) -> Self;
  #[endpoint(post = "/ask")]
  async fn ask(&mut self, question: String, ctx: InvocationContext)
    -> Result<u32, AppError>;
  #[endpoint(get = "/charts/{n}")]
  fn open(&self, n: u32, ctx: InvocationContext) -> Option<Png>;
}
struct PrivateChartsAgentImpl { charts: Vec<Chart> }
#[agent_implementation]
impl PrivateChartsAgent for PrivateChartsAgentImpl {
  fn new(_team: String) -> Self { Self { charts: vec![] } }
  async fn ask(&mut self, question: String, ctx: InvocationContext)
    -> Result<u32, AppError> {
    // the agent charts a signed-in user's question for that user:
    let png = answer_with_chart(&question).await?;
    let asked_by = ctx.caller().original().principal_ref()
      .cloned().ok_or("sign-in required")?;
    self.charts.push(Chart { asked_by, png }); //@
    Ok(self.charts.len() as u32)
  }
  fn open(&self, n: u32, ctx: InvocationContext) -> Option<Png> {
    let made = self.charts.get(n.checked_sub(1)? as usize)?;
    let me = ctx.caller().original().principal_ref()?;
    // anyone else, even signed in, gets a 404:
    if !me.equals(&made.asked_by) { return None; } //@
    Some(Png::from_inline(made.png.clone(), PngType::Png))
  }
}
