-- SPDX-License-Identifier: GPL-3.0-only
-- surfcore slang status is candidate/confirmed/rejected (src/slang-learner.js).
-- P3's CHECK used `pending` as a stand-in; accept both so existing rows stay
-- valid and new writes can use the surfcore word.
ALTER TABLE surf_slang DROP CONSTRAINT IF EXISTS surf_slang_status_check;
ALTER TABLE surf_slang
    ADD CONSTRAINT surf_slang_status_check
    CHECK (status IN ('candidate', 'pending', 'confirmed', 'rejected'));
