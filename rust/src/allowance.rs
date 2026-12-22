//! Attribution of a failed allowance transfer from diagnostic events.

use crate::{
    Contract,
    order::{LimitOrder, PlacementMode},
    scval,
};
use stellar_xdr::{
    ContractEventBody, ContractEventType, ContractEventV0, DiagnosticEvent, ScError, ScVal,
};
pub const ALLOWANCE_ERROR: u32 = 9;

fn diagnostic(event: &DiagnosticEvent) -> Option<&ContractEventV0> {
    let ContractEventBody::V0(body) = &event.event.body;
    (!event.in_successful_contract_call && event.event.type_ == ContractEventType::Diagnostic)
        .then_some(body)
}

fn emitter(event: &DiagnosticEvent) -> Option<Contract> {
    event.event.contract_id.as_ref().map(|id| Contract(id.0.0))
}

fn symbol(value: &ScVal, name: &str) -> bool {
    matches!(value, ScVal::Symbol(symbol) if symbol.0.as_slice() == name.as_bytes())
}

fn message(value: &ScVal, text: &str) -> bool {
    matches!(value, ScVal::String(value) if value.0.as_slice() == text.as_bytes())
}

fn arguments(value: &ScVal) -> &[ScVal] {
    match value {
        ScVal::Vec(Some(values)) => values.as_slice(),
        _ => &[],
    }
}

fn allowance_topic(body: &ContractEventV0) -> bool {
    matches!(body.topics.as_slice(), [topic, ScVal::Error(ScError::Contract(ALLOWANCE_ERROR))]
        if symbol(topic, "error"))
}

/// Attributes the terminal failure to settlement's direct funding call. The caller still
/// needs to establish that the token is a Stellar Asset Contract.
pub fn failing_token(
    events: &[String],
    order: &LimitOrder,
    settlement: Contract,
    xlm: Contract,
) -> Option<Contract> {
    if order.placement_mode != PlacementMode::ContractOnChain {
        return None;
    }
    let mut trace = events
        .iter()
        .rev()
        .map(|raw| scval::from_base64::<DiagnosticEvent>(raw));
    let mut event = trace.next()??;
    let body = diagnostic(&event)?;
    // The host may finish the cascade with the failed top-level VM call.
    if matches!(body.topics.as_slice(), [topic] if symbol(topic, "log")) {
        if emitter(&event) != Some(settlement)
            || !matches!(arguments(&body.data), [text, function, ScVal::Error(ScError::Contract(ALLOWANCE_ERROR))]
                if message(text, "VM call trapped with HostError") && symbol(function, "fill"))
        {
            return None;
        }
        event = trace.next()??;
    }
    // Require settlement's propagation of the transfer_from failure. Other errors at the
    // settlement may appear after propagation, while the VM call is unwinding.
    let propagated = loop {
        let body = diagnostic(&event)?;
        if emitter(&event) != Some(settlement) || !allowance_topic(body) {
            return None;
        }
        if let [text, function, args] = arguments(&body.data)
            && message(text, "contract call failed")
        {
            if !symbol(function, "transfer_from") {
                return None;
            }
            break args.clone();
        }
        event = trace.next()??;
    };
    let origin = trace.next()??;
    if !allowance_topic(diagnostic(&origin)?) {
        return None;
    }
    let token = emitter(&origin)?;
    let call = trace.next()??;
    let body = diagnostic(&call)?;
    if emitter(&call) != Some(settlement)
        || !matches!(body.topics.as_slice(), [topic, ScVal::Bytes(target), function]
            if symbol(topic, "fn_call") && target.0.as_slice() == token.0 && symbol(function, "transfer_from"))
        || body.data != propagated
    {
        return None;
    }
    let spender = settlement.to_sc_val();
    let matches_amount = |amount: u128| {
        i128::try_from(amount).ok().is_some_and(|amount| {
            arguments(&body.data)
                == [
                    spender.clone(),
                    scval::address(&order.maker),
                    spender.clone(),
                    scval::i128_val(amount),
                ]
        })
    };
    ((Some(token) == order.sell_contract() && matches_amount(order.sell_amount))
        || (token == xlm && matches_amount(order.executor_reward_xlm)))
    .then_some(token)
}
