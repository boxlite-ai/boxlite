/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { CanActivate, ExecutionContext, Injectable } from '@nestjs/common'
import { OrganizationAuthContext } from '../../common/interfaces/auth-context.interface'
import { billingAdmission } from '../services/billing-admission'

/** Runs after the target organization and the caller's permissions are resolved. */
@Injectable()
export class BillingAdmissionGuard implements CanActivate {
  canActivate(context: ExecutionContext): boolean {
    const { user } = context.switchToHttp().getRequest<{ user: OrganizationAuthContext }>()
    billingAdmission.assertAllowed(user.organizationId)
    return true
  }
}
