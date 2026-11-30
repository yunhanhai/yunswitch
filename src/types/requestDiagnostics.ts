export type RequestPhase =
  | "sending"
  | "coolingDown"
  | "recoveryQueued"
  | "retrying"
  | "failingOver"
  | "streaming"
  | "succeeded"
  | "failed"
  | "cancelled"
  | "timedOut"
  | "unconfirmed";

export type RequestReason =
  | "retryAfter"
  | "rateLimitBackoff"
  | "sharedCooldown"
  | "recoveryPermit"
  | "rateLimitRecovery"
  | "transientBackoff"
  | "requestCorrection"
  | "proxyStopped"
  | "clientDisconnected"
  | "upstreamCancelled"
  | "observationLimit"
  | "unsupportedResponse";

export type RequestErrorClass =
  | "rateLimited"
  | "billing"
  | "authentication"
  | "permission"
  | "invalidRequest"
  | "noProvider"
  | "network"
  | "timeout"
  | "recoveryBudget"
  | "upstream"
  | "responseTooLarge"
  | "responseInterrupted"
  | "incomplete"
  | "recoveryWaitLimit"
  | "internal";

export type RequestBudgetSource =
  | "providerOverride"
  | "application"
  | "disabled"
  | "recoveryRemaining";

export interface RequestBudgetLimit {
  milliseconds: number;
  source: RequestBudgetSource;
}

export interface RequestBudget {
  firstByte?: RequestBudgetLimit;
  idle?: RequestBudgetLimit;
  nonStreaming?: RequestBudgetLimit;
  recovery?: {
    milliseconds: number;
    source: "providerOverride" | "carriedRecovery";
  };
  providerAttemptLimit: number;
  sameProviderRetryLimit: number;
  rateLimitRetryEnabled: boolean;
  rateLimitWaitLimitMs: number;
}

export type RecoveryStopReason =
  | "statefulRequest"
  | "responseCommitted"
  | "nonRetryable"
  | "accountRoute"
  | "recoveryBudgetExhausted"
  | "providerAttemptLimit"
  | "noMoreCandidates";

export interface RequestStep {
  phase: RequestPhase;
  attempt: number;
  offsetMs: number;
  elapsedMs: number;
  providerRef?: string;
  model?: string;
  reason?: RequestReason;
  plannedWaitMs?: number;
  waitLimitMs?: number;
  recoveryBudgetRemainingMs?: number;
  budget?: RequestBudget;
  recoveryStopReason?: RecoveryStopReason;
  error?: { class: RequestErrorClass; httpStatus?: number };
}

export interface RequestSummary {
  id: string;
  appType: string;
  startedAtMs: number;
  elapsedMs: number;
  attempts: number;
  current: RequestStep;
}

export interface RequestDetail extends RequestSummary {
  steps: RequestStep[];
  omittedSteps: number;
}

export interface RequestDiagnosticsSnapshot {
  active: RequestSummary[];
  recent: RequestSummary[];
  untrackedActive: number;
}
