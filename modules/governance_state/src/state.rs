//! Acropolis Governance State: State storage

use crate::{
    alonzo_babbage_voting::AlonzoBabbageVoting, conway_voting::ConwayVoting,
    VotingRegistrationState,
};
use acropolis_common::validation::ValidationOutcomes;
use acropolis_common::{
    messages::{
        DRepStakeDistributionMessage, DRepStateMessage, GovernanceOutcomesMessage,
        GovernanceProceduresMessage, ProtocolParamsMessage, SPODefaultVoteMessage,
        SPOStakeDistributionMessage,
    },
    protocol_params::ProtocolVersion,
    validation::{GovernanceValidationError, ValidationError},
    BlockInfo, DRepCredential, DelegatedStake, DelegatedStakeDefaultVote, Era, GovActionId,
    Lovelace, PoolId, ProposalProcedure, TxHash, Voter, VotingProcedure,
};
use anyhow::{anyhow, bail, Result};
use hex::ToHex;
use imbl::HashMap;
use tracing::debug;

#[derive(Default, Clone)]
pub struct State {
    pub drep_stake_messages_count: usize,

    current_era: Era,
    drep_stake: HashMap<DRepCredential, Lovelace>,
    drep_no_confidence: u64,
    drep_abstain: u64,
    spo_stake: HashMap<PoolId, DelegatedStake>,
    spo_default_vote: Vec<(PoolId, DelegatedStakeDefaultVote)>,

    alonzo_babbage_voting: AlonzoBabbageVoting,
    conway_voting: ConwayVoting,
}

impl State {
    pub fn new(
        verification_output_file: Option<String>,
        verify_votes_files: Option<String>,
        verify_aggregated_votes_file: Option<String>,
    ) -> Result<Self> {
        Ok(Self {
            conway_voting: ConwayVoting::new(
                verification_output_file,
                verify_votes_files,
                verify_aggregated_votes_file,
            )?,
            ..Default::default()
        })
    }

    /// Update current fields to new epoch values. The function should be called
    /// after all block processing is done.
    pub fn advance_epoch(&mut self, epoch_blk: &BlockInfo) -> Result<()> {
        if !epoch_blk.new_epoch {
            bail!("Block {epoch_blk:?} must start a new epoch");
        }
        self.current_era = epoch_blk.era; // If era is the same -- no problem
        self.alonzo_babbage_voting.advance_epoch(epoch_blk);
        Ok(())
    }

    pub async fn handle_protocol_parameters(
        &mut self,
        message: &ProtocolParamsMessage,
    ) -> Result<()> {
        if let Some(ps) = &message.params.shelley {
            self.alonzo_babbage_voting.update_parameters(ps.epoch_length, ps.update_quorum);

            if message.params.conway.is_some() {
                let bootstrap = ps.protocol_params.protocol_version.is_chang()?;
                self.conway_voting.update_parameters(&message.params.conway, bootstrap)
            }
        } else if message.params.conway.is_some() {
            bail!("Impossible parameters combination: Shelley is missing, but Conway is present.");
        }

        Ok(())
    }

    pub async fn handle_drep_stake(
        &mut self,
        drep_message: &DRepStakeDistributionMessage,
        drep_state_message: &DRepStateMessage,
        spo_message: &SPOStakeDistributionMessage,
        spo_default_vote_message: &SPODefaultVoteMessage,
    ) -> Result<()> {
        self.drep_stake_messages_count += 1;
        let filtered_dreps = drep_message
            .drdd
            .dreps
            .iter()
            .filter(|(cred, _)| !drep_state_message.inactive_dreps.contains(cred))
            .cloned();

        self.drep_stake = HashMap::from_iter(filtered_dreps);
        self.drep_no_confidence = drep_message.drdd.no_confidence;
        self.drep_abstain = drep_message.drdd.abstain;
        self.spo_stake = HashMap::from_iter(spo_message.spos.iter().cloned());
        self.spo_default_vote = spo_default_vote_message.default_vote.clone();

        Ok(())
    }

    /// Implementation of governance message processing handle
    pub async fn handle_governance(
        &mut self,
        block: &BlockInfo,
        governance_message: &GovernanceProceduresMessage,
    ) -> Result<ValidationOutcomes> {
        if block.era < Era::Conway {
            // Alonzo-Babbage governance
            if !(governance_message.proposal_procedures.is_empty()
                && governance_message.voting_procedures.is_empty())
            {
                let mut outcomes = ValidationOutcomes::new();
                outcomes.push(ValidationError::BadGovernance(
                    GovernanceValidationError::WrongProtocolForGovernance(ProtocolVersion::chang()),
                ));
                return Ok(outcomes);
            }

            if !governance_message.alonzo_babbage_updates.is_empty() {
                self.alonzo_babbage_voting
                    .process_update_proposals(block, &governance_message.alonzo_babbage_updates)
                    .map_err(|e| anyhow!("Error handling Babbage governance_message: '{e}'"))?;
            }

            Ok(ValidationOutcomes::new())
        } else {
            // Conway governance
            let mut outcomes = ValidationOutcomes::new();
            for pproc in &governance_message.proposal_procedures {
                outcomes.merge(
                    &mut self
                        .conway_voting
                        .insert_proposal_procedure(block.epoch, pproc)
                        .map_err(|e| anyhow!("Error handling Conway governance_message: '{e}'"))?,
                );
            }

            for (trans, vproc) in &governance_message.voting_procedures {
                for (voter, voter_votes) in vproc.votes.iter() {
                    outcomes.merge(
                        &mut self
                            .conway_voting
                            .insert_voting_procedure(block.epoch, voter, trans, voter_votes)
                            .map_err(|e| {
                                anyhow!(
                                    "Error handling Conway voting block {}, trans {} '{e}'",
                                    block.number,
                                    trans.encode_hex::<String>(),
                                )
                            })?,
                    );
                }
            }
            Ok(outcomes)
        }
    }

    fn recalculate_voting_state(&self, new_epoch: u64) -> Result<VotingRegistrationState> {
        let drep_stake = self.drep_stake.values().sum();

        // The ledger ratifies with the epoch that just ended as current epoch and ignores
        // members whose term is over (expiration epoch < current epoch). The DRep pulser
        // that ratifies at the start of `new_epoch` was started at the start of the previous
        // epoch, with that epoch as `dpCurrentEpoch` (`Cardano.Ledger.Conway.Governance.DRepPulser`),
        // which becomes `reCurrentEpoch`, checked against each member's expiration in
        // `committeeAcceptedRatio` (`Cardano.Ledger.Conway.Rules.Ratify`).
        let ratification_epoch = new_epoch.saturating_sub(1);
        let committee_usize = self
            .conway_voting
            .get_conway_params()?
            .committee
            .count_members_active_at(ratification_epoch);
        let committee = committee_usize
            .try_into()
            .map_err(|e| anyhow!("Commitee size: conversion usize -> u64 failed, {e}"))?;

        let spo_stake = self.spo_stake.values().map(|ds| ds.active).sum();

        Ok(VotingRegistrationState::new(
            spo_stake,
            drep_stake,
            self.drep_no_confidence,
            self.drep_abstain,
            committee,
        ))
    }

    /// Loops through all actions and checks their status for the `new_epoch`
    /// All incoming data (parameters for the epoch, drep distribution, etc)
    /// should already be actual at this moment.
    pub fn process_new_epoch(
        &mut self,
        new_block: &BlockInfo,
    ) -> Result<GovernanceOutcomesMessage> {
        let mut output = GovernanceOutcomesMessage {
            alonzo_babbage_outcomes: self.alonzo_babbage_voting.finalize_voting(new_block)?,
            ..Default::default()
        };

        if self.current_era >= Era::Conway {
            // Last chance to print actual votes; later they'll be cleaned
            self.conway_voting.log_conway_voting_stats(new_block.epoch);
            let voting_state = self.recalculate_voting_state(new_block.epoch)?;
            let ratified = self.conway_voting.finalize_conway_voting(
                new_block,
                &voting_state,
                &self.drep_stake,
                &self.spo_stake,
                &self.spo_default_vote,
            )?;
            self.conway_voting.update_action_status_with_outcomes(new_block.epoch, &ratified)?;
            self.conway_voting.include_pending_votes()?;
            let acc = ratified.iter().filter(|oc| oc.voting.accepted).count();

            debug!(
                "Conway voting, epoch {} ({}): {voting_state}, total {} actions, {acc} accepted",
                new_block.epoch,
                new_block.era,
                ratified.len()
            );

            debug!(
                "Conway voting: new epoch {}, outcomes: {ratified:?}",
                new_block.epoch
            );
            output.conway_outcomes = ratified;
        }

        self.conway_voting.print_outcome_to_verify(&output.conway_outcomes)?;
        Ok(output)
    }

    pub fn log_stats(&self) {
        debug!(
            "{}, {}, drep stake msgs (size): {} ({})",
            self.alonzo_babbage_voting.get_stats(),
            self.conway_voting.get_stats(),
            self.drep_stake_messages_count,
            self.drep_stake.len(),
        );
    }

    /// Get list of actual voting proposals
    pub fn list_proposals(&self) -> Vec<GovActionId> {
        self.conway_voting.proposals.keys().cloned().collect()
    }

    /// Get details for a specific proposal
    pub fn get_proposal(&self, id: &GovActionId) -> Option<ProposalProcedure> {
        self.conway_voting.proposals.get(id).map(|(_epoch, prop)| prop.clone())
    }

    /// Get list of votes for a specific proposal
    pub fn get_proposal_votes(
        &self,
        proposal_id: &GovActionId,
    ) -> Result<std::collections::HashMap<Voter, (TxHash, VotingProcedure)>> {
        match self.conway_voting.votes.get(proposal_id) {
            Some(all_votes) => Ok(all_votes.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            None => Err(anyhow::anyhow!(
                "Governance action: {:?} not found",
                proposal_id
            )),
        }
    }

    /// Get a reference to the conway voting state
    pub fn get_conway_voting(&self) -> &ConwayVoting {
        &self.conway_voting
    }

    /// Get a mutable reference to the conway voting state
    pub fn get_conway_voting_mut(&mut self) -> &mut ConwayVoting {
        &mut self.conway_voting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acropolis_common::{
        hash::Hash, protocol_params::ConwayParams, rational_number::RationalNumber, Committee,
        Credential,
    };
    use std::collections::HashMap as StdHashMap;

    /// Preview committee after the epoch-994 update: four members whose term ends at 1007
    /// (never removed) and three whose term ends at 1356.
    fn state_with_preview_committee() -> State {
        let member = |byte: u8, expiration_epoch: u64| {
            (
                Credential::ScriptHash(Hash::new([byte; 28])),
                expiration_epoch,
            )
        };
        let params = ConwayParams {
            committee: Committee {
                members: StdHashMap::from([
                    member(1, 1007),
                    member(2, 1007),
                    member(3, 1007),
                    member(4, 1007),
                    member(5, 1356),
                    member(6, 1356),
                    member(7, 1356),
                ]),
                threshold: RationalNumber::new(2, 3),
            },
            ..Default::default()
        };
        let mut state = State::default();
        state.conway_voting.update_parameters(&Some(params), false);
        state
    }

    #[test]
    fn committee_size_uses_the_epoch_that_just_ended() -> Result<()> {
        let state = state_with_preview_committee();

        // Ratification at the start of 1008 is done for epoch 1007: members expiring at
        // 1007 are still in their term.
        assert_eq!(state.recalculate_voting_state(1008)?.committee_size(), 7);
        // Ratification at the start of 1009 is done for epoch 1008: they are not.
        assert_eq!(state.recalculate_voting_state(1009)?.committee_size(), 3);
        Ok(())
    }
}
