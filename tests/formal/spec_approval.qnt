// Spec approval (PR6): a spec must verify before review, every revision
// produces a new candidate hash, and the plan may be presented only after an
// approval of the CURRENT candidate — never a superseded one.
module spec_approval {
  type Status = Idle | Reviewing | Approved | Revising | Presented

  var status: Status
  var candidate: int        // hash generation of the current candidate
  var approvedAt: int       // generation the user approved; 0 = none
  var verified: bool        // current candidate passed verification

  action init = all {
    status' = Idle,
    candidate' = 0,
    approvedAt' = 0,
    verified' = false,
  }

  // The model submits a spec; verification either passes and review starts,
  // or fails and nothing is presented to the user.
  action submit = all {
    status == Idle or status == Revising,
    candidate' = candidate + 1,
    verified' = true,
    status' = Reviewing,
    approvedAt' = approvedAt,
  }

  action submitFailing = all {
    status == Idle or status == Revising,
    verified' = false,
    status' = status,
    candidate' = candidate,
    approvedAt' = approvedAt,
  }

  // Approval pins the current generation only.
  action approve = all {
    status == Reviewing,
    verified,
    status' = Approved,
    approvedAt' = candidate,
    candidate' = candidate,
    verified' = verified,
  }

  // Revision feedback: a new submission is required before any approval.
  action revise = all {
    status == Reviewing,
    status' = Revising,
    approvedAt' = 0,
    candidate' = candidate,
    verified' = verified,
  }

  // The plan may be presented only on the current approved generation.
  action present = all {
    status == Approved,
    approvedAt == candidate,
    status' = Presented,
    candidate' = candidate,
    approvedAt' = approvedAt,
    verified' = verified,
  }

  action step = any { submit, submitFailing, approve, revise, present }

  val noPresentationOfUnapproved =
    (status == Presented) implies (approvedAt == candidate and approvedAt > 0)
  val approvalRequiresVerification =
    (approvedAt > 0) implies verified
  val revisionClearsApproval =
    (status == Revising or status == Reviewing) implies
      (approvedAt == 0 or approvedAt == candidate)
  val safety =
    noPresentationOfUnapproved and approvalRequiresVerification and revisionClearsApproval
}
