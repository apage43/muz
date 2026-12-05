//! Swapping one node's kernel, for a graph owner that must rebuild a kernel
//! in place (a hosted plugin reactivated after a restart request).
use super::*;

impl GraphExecutor {
    /// Puts `kernel` in place of `id`'s kernel and returns the old one. The
    /// node keeps its place, routing and state flags; the new kernel's
    /// latency takes effect through [`Self::refresh_latency`], which the
    /// caller runs next. An offline render in progress cannot continue
    /// across a swap: the next offline call starts a fresh aligned stream.
    pub fn replace_kernel(
        &mut self,
        id: NodeId,
        kernel: Box<dyn AudioKernel>,
    ) -> Result<Box<dyn AudioKernel>, GraphError> {
        self.check_usable()?;
        let node = self
            .nodes_mut()
            .find(|node| node.id == id)
            .ok_or(GraphError::UnknownNode(id))?;
        let old = std::mem::replace(&mut node.kernel, kernel);
        node.silent = false;
        self.aligned_next = None;
        self.live_next = None;
        Ok(old)
    }
}
