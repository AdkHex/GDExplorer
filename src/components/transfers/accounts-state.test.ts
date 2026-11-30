import { describe, expect, it } from 'vitest'
import {
  accountState,
  diagnose,
  type AccountUsage,
  type AccountsReport,
} from './accounts-state'

const NOW = 1_800_000_000

function account(overrides: Partial<AccountUsage> = {}): AccountUsage {
  return {
    file: 'sa-upload-01.json',
    email: 'sa-upload-01@sa-drive-u-ff81b3.iam.gserviceaccount.com',
    project: 'sa-drive-u-ff81b3',
    backup: false,
    usedBytes: 0,
    limitBytes: 750e9,
    limitedUntil: null,
    hold: null,
    strikes: 0,
    reason: null,
    evidence: null,
    check: null,
    easesAt: null,
    ...overrides,
  }
}

function report(overrides: Partial<AccountsReport> = {}): AccountsReport {
  return {
    accounts: [],
    destinationProblem: null,
    usingBackup: false,
    hasBackupFolder: false,
    ...overrides,
  }
}

describe('accountState', () => {
  it('does not draw a refused, untested account as full', () => {
    const state = accountState(
      account({
        limitedUntil: NOW + 20 * 60,
        hold: 'unconfirmed',
        strikes: 1,
        reason: 'Error 403: User rate limit exceeded., userRateLimitExceeded',
      }),
      NOW
    )
    expect(state.label).toBe('Refused · testing (20m at most)')
    expect(state.tone).toBe('warn')
    expect(state.full).toBe(false)
    expect(state.explanation).toMatch(/project's shared request quota/)
    expect(state.googleSaid).toMatch(/User rate limit exceeded/)
  })

  it('shows a confirmed limit as full, with how it was confirmed', () => {
    const state = accountState(
      account({
        usedBytes: 18.1e9,
        limitedUntil: NOW + 5 * 3600,
        hold: 'dailyLimit',
        evidence:
          'A test upload was refused while sa-upload-07 in the same project uploaded fine.',
      }),
      NOW
    )
    expect(state.label).toBe('Daily limit · free in 5h 0m')
    expect(state.full).toBe(true)
    expect(state.explanation).toMatch(/sa-upload-07/)
  })

  it('says the project quota is not the account', () => {
    const state = accountState(
      account({ limitedUntil: NOW + 180, hold: 'projectQuota' }),
      NOW
    )
    expect(state.label).toBe('Project quota · back in 3m')
    expect(state.full).toBe(false)
  })

  it('reports a passed test, and an expired hold as available', () => {
    expect(
      accountState(
        account({
          check: {
            verdict: 'canUpload',
            detail: '',
            evidence: '',
            checkedAt: NOW - 120,
          },
        }),
        NOW
      ).label
    ).toBe('Can upload · tested 2m ago')
    expect(
      accountState(account({ limitedUntil: NOW - 1, hold: 'dailyLimit' }), NOW)
        .label
    ).toBe('Available')
  })
})

describe('diagnose', () => {
  it('puts a full destination first, as nobody’s account', () => {
    const lines = diagnose(
      report({
        destinationProblem: {
          verdict: 'storageFull',
          detail:
            "Error 403: The user's Drive storage quota has been exceeded., storageQuotaExceeded",
          folderId: 'abc',
          checkedAt: NOW,
        },
      }),
      NOW
    )
    expect(lines[0]?.tone).toBe('bad')
    expect(lines[0]?.text).toMatch(/owns the shared drive/)
  })

  it('names the shared project when accounts are refused together', () => {
    const lines = diagnose(
      report({
        accounts: [
          account({ limitedUntil: NOW + 600, hold: 'unconfirmed' }),
          account({
            file: 'sa-upload-02.json',
            limitedUntil: NOW + 120,
            hold: 'projectQuota',
          }),
          account({
            file: 'sa-upload-03.json',
            limitedUntil: NOW + 3600,
            hold: 'dailyLimit',
          }),
        ],
      }),
      NOW
    )
    expect(lines.map(line => line.text)).toEqual([
      '1 account at its own daily limit, confirmed by a test upload.',
      expect.stringMatching(
        /^1 account refused and being tested · 1 account paused for the project quota\. Every account in project sa-drive-u-ff81b3 shares one request quota/
      ),
    ])
  })

  it('says when uploads have moved to the backup folder', () => {
    const lines = diagnose(
      report({
        hasBackupFolder: true,
        usingBackup: true,
        accounts: [
          account({ limitedUntil: NOW + 3600, hold: 'dailyLimit' }),
          account({ file: 'spare.json', backup: true }),
        ],
      }),
      NOW
    )
    expect(lines.at(-1)?.text).toBe(
      'Uploads are using the backup folder (1 of 1 free), because every main account is set aside. They go back to the main folder as soon as one frees up.'
    )
  })
})
