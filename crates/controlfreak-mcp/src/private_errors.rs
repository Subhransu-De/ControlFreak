//! Keeps received values out of the errors rmcp answers on its own.
//!
//! rmcp refuses a malformed `tools/call` before this crate sees it, and its error data quotes the
//! value it could not read. Arguments carry typed text, so that detail is dropped here.

use rmcp::{
    RoleServer,
    model::JsonRpcMessage,
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::Transport,
};

pub(super) struct PrivateErrors<T>(pub(super) T);

impl<T: Transport<RoleServer>> Transport<RoleServer> for PrivateErrors<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        mut item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let JsonRpcMessage::Error(response) = &mut item
            && response
                .error
                .data
                .as_ref()
                .is_some_and(|data| data.get("detail").is_some())
        {
            response.error.data = None;
        }
        self.0.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleServer>>> + Send {
        self.0.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.0.close()
    }
}
