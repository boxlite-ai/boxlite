import { Injectable } from '@nestjs/common'
import { CommerceBoxLimitService } from './commerce-box-limit.service'
import { OrganizationBoxLimitsService } from '../organization/services/organization-box-limits.service'
import { Organization } from '../organization/entities/organization.entity'
import { BoxCreationQuotaService } from '../box/services/box-creation-quota.service'
import { BoxRepository } from '../box/repositories/box.repository'
import { BoxCreationCompensationService } from '../box/services/box-creation-compensation.service'
import { Box } from '../box/entities/box.entity'
import { BoxCreationAdmission } from '../box/enums/box-creation-admission.enum'
import { BOX_CREATION_LIMIT_EXCLUDED_STATES } from '../box/repositories/box.repository'
import { assertWithinPerBoxLimits } from '../box/services/per-box-limits'
import { SpeculativeAdmissionWork } from '../box/services/box.service'
import { TypedConfigService } from '../config/typed-config.service'

@Injectable()
export class SpeculativeCreateAdmissionService {
  constructor(
    private readonly commerce: CommerceBoxLimitService,
    private readonly organizationBoxLimits: OrganizationBoxLimitsService,
    private readonly creationQuota: BoxCreationQuotaService,
    private readonly boxRepository: BoxRepository,
    private readonly compensation: BoxCreationCompensationService,
    private readonly configService: TypedConfigService,
  ) {}

  isEnabled(): boolean {
    // Post-dispatch quota reservations require Redis quota.
    return this.creationQuota.enabled && this.configService.get('boxCreationSpeculativeCreate.enabled') === true
  }

  start(organization: Organization): SpeculativeAdmissionWork {
    return {
      maxCreatedBoxes: this.commerce.resolveMaxCreatedBoxes(organization.id),
      resourceLimits: this.organizationBoxLimits.resolve(organization),
    }
  }

  async finalize(
    box: Pick<Box, 'id' | 'organizationId'>,
    work: SpeculativeAdmissionWork,
    requested: { cpu: number; mem: number; disk: number },
  ): Promise<Box> {
    const [maxCreatedBoxes, limits] = await Promise.all([work.maxCreatedBoxes, work.resourceLimits])
    assertWithinPerBoxLimits(requested.cpu, requested.mem, requested.disk, limits)

    let reserved = false
    try {
      if (maxCreatedBoxes !== undefined) {
        await this.creationQuota.reserveExisting(box.organizationId, box.id, maxCreatedBoxes)
        reserved = true
      }
      const admitted = await this.boxRepository.transitionCreationAdmission(
        box.id,
        BoxCreationAdmission.PENDING,
        BoxCreationAdmission.ADMITTED,
      )
      await this.creationQuota.trackCommitted(box.organizationId, box.id)
      const current = await this.boxRepository.findOne({ where: { id: box.id } })
      if (current && BOX_CREATION_LIMIT_EXCLUDED_STATES.includes(current.state)) {
        await this.creationQuota.releaseExisting(box.organizationId, box.id)
      }
      return admitted
    } catch (error) {
      if (reserved) await this.creationQuota.releaseExisting(box.organizationId, box.id)
      throw error
    }
  }

  async reject(box: Pick<Box, 'id' | 'organizationId'>, reason: unknown): Promise<void> {
    await Promise.allSettled([
      this.boxRepository.transitionCreationAdmission(
        box.id,
        BoxCreationAdmission.PENDING,
        BoxCreationAdmission.REJECTED,
        reason instanceof Error ? reason.toString() : String(reason),
      ),
      this.creationQuota.releaseExisting(box.organizationId, box.id),
    ])
    void this.compensation.request(box.id)
  }
}
